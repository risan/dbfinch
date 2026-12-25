//! The bar above the editor that finds and replaces text in the active tab.

use egui::{Color32, Key, Modifiers, Response, RichText, Stroke, Ui, Vec2};
use egui_phosphor::regular as icon;

use super::app::App;
use super::editor::{self, EditorState, Marks};
use super::{format_number, widgets};
use crate::find::{self, Match, Query};
use crate::theme;

const ROW: f32 = 26.0;
const GAP: f32 = 4.0;
/// The buttons and the counter beside the fields.
const CONTROLS: f32 = 292.0;
const COUNTER: f32 = 92.0;
/// A longer selection is not something to search for.
const LONGEST_SEED: usize = 200;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Place {
    #[default]
    Find,
    Replace,
    Editor,
}

/// One bar for the whole window: it stays when the tab changes.
#[derive(Default)]
pub struct FindBar {
    pub open: bool,
    pub replacing: bool,
    pub query: Query,
    pub with: String,
    /// Gets the keyboard in this frame.
    focus: Option<Place>,
    /// Gets it in the next frame. In the frame of a click, widgets that are drawn
    /// after the clicked one give it up again.
    focus_later: Option<Place>,
    /// The field used last.
    field: Place,
    /// Whether the bar had the keyboard when it was last drawn. egui may take it
    /// away before Esc gets here.
    had_focus: bool,
    /// Tab and character where typing in the field starts to search.
    from: (u64, usize),
    /// The tab and the selection by the user that the search was taken from.
    own: Option<(u64, (usize, usize))>,
    cache: Option<Cache>,
}

/// The matches for one query and text.
struct Cache {
    query: Query,
    text: String,
    found: Vec<Match>,
}

impl FindBar {
    pub fn height(&self) -> f32 {
        let rows = if self.replacing { 2.0 } else { 1.0 };
        rows * (ROW + GAP) + GAP + 2.0
    }

    fn matches(&mut self, text: &str) -> &[Match] {
        let valid = |cache: &Cache| cache.query == self.query && cache.text == text;

        if !self.cache.as_ref().is_some_and(valid) {
            self.cache = Some(Cache {
                query: self.query.clone(),
                text: text.to_owned(),
                found: find::matches(text, &self.query),
            });
        }

        self.cache.as_ref().map_or(&[], |cache| &cache.found)
    }

    pub fn marks(&mut self, editor: &EditorState) -> Marks<'_> {
        if !self.open {
            return Marks::default();
        }

        let found = self.matches(&editor.text);
        Marks {
            found,
            current: find::current(found, editor.cursor),
        }
    }
}

pub fn editor_id(tab: u64) -> egui::Id {
    egui::Id::unique(("editor", tab))
}

fn find_id() -> egui::Id {
    egui::Id::unique("find-text")
}

fn replace_id() -> egui::Id {
    egui::Id::unique("find-with")
}

fn selection_start(editor: &EditorState) -> usize {
    editor.cursor.0.min(editor.cursor.1)
}

impl App {
    /// Opens the bar, or goes back to it, and searches for the selected words.
    pub fn open_find(&mut self, ctx: &egui::Context, replacing: bool) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };

        if let Some(range) = tab.editor.selection_bytes() {
            let selected = &tab.editor.text[range];

            if !selected.contains('\n') && selected.chars().count() <= LONGEST_SEED {
                self.find.query.text = selected.to_owned();

                // While the bar is open it is a match like every other: what runs
                // must not depend on how it was selected.
                if tab.editor.mark_found() {
                    self.find.own = Some((tab.id, tab.editor.cursor));
                }
            }
        }

        self.find.from = (tab.id, selection_start(&tab.editor));
        self.find.open = true;
        self.find.replacing = replacing;
        self.find.focus = Some(Place::Find);

        // Typing replaces what is there.
        let mut state = egui::TextEdit::load_state(ctx, find_id()).unwrap_or_default();
        let end = egui::text::CCursor::new(self.find.query.text.chars().count());
        let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), end);
        state.cursor.set_char_range(Some(all));
        state.store(ctx, find_id());
    }

    /// Esc: closes the bar if it or the editor has the keyboard. Returns whether it did.
    pub fn escape_find(&mut self, ctx: &egui::Context) -> bool {
        let Some(id) = self.active_tab().map(|tab| editor_id(tab.id)) else {
            return false;
        };

        if !self.find.open || !(self.find.had_focus || ctx.memory(|m| m.had_focus_last_frame(id))) {
            return false;
        }

        self.close_find();
        self.find.had_focus = false;
        self.find.focus = Some(Place::Editor);
        true
    }

    fn close_find(&mut self) {
        self.find.open = false;

        // What the user selected is a selection again.
        if let Some((id, cursor)) = self.find.own.take()
            && let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id)
            && tab.editor.cursor == cursor
        {
            tab.editor.forget_found();
        }
    }

    /// Selects the next or the previous match.
    pub fn go_to_match(&mut self, ctx: &egui::Context, forward: bool) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let cursor = tab.editor.cursor;
        let found = self.find.matches(&tab.editor.text);
        let index = if forward {
            find::next(found, cursor)
        } else {
            find::previous(found, cursor)
        };

        if let Some(chars) = index.map(|index| found[index].chars.clone()) {
            self.find.from = (tab.id, chars.start);
            self.select_match(ctx, chars);
        }
    }

    fn select_match(&mut self, ctx: &egui::Context, chars: std::ops::Range<usize>) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            editor::select_match(ctx, editor_id(tab.id), &mut tab.editor, chars);
        }
    }

    /// After the search changed: the first match from where the search began.
    /// If there is none, the cursor goes back there while the user types.
    fn search_again(&mut self, ctx: &egui::Context, typed: bool) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let from = self.find.from.1;
        let found = self.find.matches(&tab.editor.text);
        let chars = find::next(found, (from, from)).map(|index| found[index].chars.clone());

        if let Some(chars) = chars.or(typed.then_some(from..from)) {
            self.select_match(ctx, chars);
        }
    }

    /// Replaces the selected match and goes to the next one. If none is selected, only goes.
    fn replace_match(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let found = self.find.matches(&tab.editor.text);

        if let Some(found) = find::current(found, tab.editor.cursor).map(|index| found[index].clone()) {
            let mut text = tab.editor.text.clone();
            text.replace_range(found.bytes, &self.find.with);
            let end = found.chars.start + self.find.with.chars().count();
            editor::replace_text(ctx, editor_id(tab.id), &mut tab.editor, text, (end, end));
        }

        self.go_to_match(ctx, true);
    }

    fn replace_all_matches(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let start = selection_start(&tab.editor);
        let with = self.find.with.clone();
        let found = self.find.matches(&tab.editor.text);

        if found.is_empty() {
            return;
        }

        // The cursor stays at the same words.
        let before = found.iter().take_while(|m| m.chars.end <= start);
        let (count, length) = before.fold((0, 0), |(count, length), m| (count + 1, length + m.chars.len()));
        let inside = found.get(count).filter(|m| m.chars.start < start);
        let start = inside.map_or(start, |m| m.chars.start);
        let cursor = start - length + count * with.chars().count();
        let total = found.len();
        let text = find::replace_all(&tab.editor.text, found, &with);

        editor::replace_text(ctx, editor_id(tab.id), &mut tab.editor, text, (cursor, cursor));
        self.find.from = (tab.id, cursor);
        self.toasts.show(format!(
            "Replaced {} match{}",
            format_number(total),
            if total == 1 { "" } else { "es" }
        ));
    }
}

/// Hands the keyboard to the editor when the bar just closed. Call before the
/// bar and the editor are drawn.
pub fn begin(ui: &Ui, app: &mut App, index: usize) {
    let focus = app.find.focus.take().or(app.find.focus_later.take());

    if focus == Some(Place::Editor) {
        let tab = &mut app.tabs[index];
        editor::focus(ui.ctx(), editor_id(tab.id), &mut tab.editor);
    } else {
        app.find.focus = focus;
    }
}

pub fn show(ui: &mut Ui, app: &mut App, index: usize) {
    let ctx = ui.ctx().clone();
    let palette = app.palette;
    let tab = &app.tabs[index];

    // While the user works in the editor, the next search begins there.
    if app.find.from.0 != tab.id || ctx.memory(|m| m.has_focus(editor_id(tab.id))) {
        app.find.from = (tab.id, selection_start(&tab.editor));
    }

    match app.find.focus.take() {
        Some(Place::Find) => ctx.memory_mut(|m| m.request_focus(find_id())),
        Some(Place::Replace) => ctx.memory_mut(|m| m.request_focus(replace_id())),
        Some(Place::Editor) | None => {}
    }

    // Not with Ctrl: Ctrl+Enter runs the statement of this match.
    let enter = |id| {
        ui.memory(|m| m.has_focus(id)).then(|| {
            ui.input_mut(|i| {
                (
                    i.consume_key(Modifiers::SHIFT, Key::Enter),
                    i.consume_key(Modifiers::NONE, Key::Enter),
                )
            })
        })
    };
    let in_find = enter(find_id()).unwrap_or_default();
    let in_replace = enter(replace_id()).unwrap_or_default();
    let mut previous = in_find.0 || in_replace.0;
    let mut next = in_find.1;
    let mut replace = in_replace.1;
    let mut replace_all = false;
    let mut typed = false;
    let mut again = false;
    let mut close = false;
    // A click beside the buttons takes the keyboard away too. Not one in a dialog
    // or a list that lies over the bar.
    let area = ui.max_rect();
    let on_bar = |pos| area.contains(pos) && ctx.layer_id_at(pos) == Some(ui.layer_id());
    let mut clicked = ctx
        .input(|i| i.pointer.interact_pos().filter(|_| i.pointer.primary_clicked()))
        .is_some_and(on_bar);
    let mut had_focus = false;

    ui.spacing_mut().item_spacing = Vec2::splat(GAP);
    ui.add_space(GAP);
    ui.horizontal_top(|ui| {
        ui.add_space(GAP);
        let width = (ui.available_width() - CONTROLS).clamp(80.0, 420.0);

        // Both fields first, so that Tab goes from one to the other.
        ui.vertical(|ui| {
            ui.set_width(width);
            let response = field(ui, find_id(), &mut app.find.query.text, "Find", width);
            typed = response.changed();
            had_focus |= response.has_focus();

            if response.gained_focus() {
                app.find.field = Place::Find;
                app.find.from.1 = selection_start(&app.tabs[index].editor);
            }

            if app.find.replacing {
                let response = field(ui, replace_id(), &mut app.find.with, "Replace with", width);
                had_focus |= response.has_focus();

                if response.gained_focus() {
                    app.find.field = Place::Replace;
                }
            }
        });

        ui.vertical(|ui| {
            let cursor = app.tabs[index].editor.cursor;
            let empty = app.find.query.text.is_empty();
            let found = app.find.matches(&app.tabs[index].editor.text);
            let any = !found.is_empty();
            let counter = match find::current(found, cursor) {
                _ if empty => String::new(),
                _ if !any => "No matches".to_owned(),
                Some(index) => format!("{} of {}", format_number(index + 1), format_number(found.len())),
                None if found.len() == 1 => "1 match".to_owned(),
                None => format!("{} matches", format_number(found.len())),
            };

            ui.horizontal(|ui| {
                let mut button = |response: Response| {
                    had_focus |= response.has_focus();
                    clicked |= response.clicked();
                    response.clicked()
                };
                let query = &mut app.find.query;

                if button(toggle(ui, "Aa", query.case, "Match case")) {
                    query.case = !query.case;
                    again = true;
                }

                if button(toggle(ui, "W", query.word, "Whole word")) {
                    query.word = !query.word;
                    again = true;
                }

                ui.allocate_ui_with_layout(
                    Vec2::new(COUNTER, ROW),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_width(COUNTER);
                        let color = if any || empty {
                            palette.text_muted
                        } else {
                            palette.error
                        };
                        ui.add(egui::Label::new(RichText::new(counter).color(color)).truncate());
                    },
                );

                previous |= button(widgets::icon_button(ui, icon::ARROW_UP, "Previous match (Shift+Enter)"));
                next |= button(widgets::icon_button(ui, icon::ARROW_DOWN, "Next match (Enter)"));

                if button(toggle(ui, icon::SWAP, app.find.replacing, "Replace (Ctrl+R)")) {
                    app.find.replacing = !app.find.replacing;
                    app.find.field = if app.find.replacing {
                        Place::Replace
                    } else {
                        Place::Find
                    };
                }

                close = button(widgets::icon_button(ui, icon::X, "Close (Esc)"));
            });

            if app.find.replacing {
                ui.horizontal(|ui| {
                    for (label, wanted) in [("Replace", &mut replace), ("Replace all", &mut replace_all)] {
                        let response = ui.add_enabled(any, egui::Button::new(label).min_size(Vec2::new(0.0, ROW)));
                        had_focus |= response.has_focus();
                        clicked |= response.clicked();
                        *wanted |= response.clicked();
                    }
                });
            }
        });
    });

    if typed || again {
        app.search_again(&ctx, typed);
    }

    if previous {
        app.go_to_match(&ctx, false);
    }

    if next {
        app.go_to_match(&ctx, true);
    }

    if replace {
        app.replace_match(&ctx);
    }

    if replace_all {
        app.replace_all_matches(&ctx);
    }

    if clicked {
        // After Replace all, Ctrl+Z takes it back at once.
        let to_editor = close || replace_all;
        app.find.focus_later = Some(if to_editor { Place::Editor } else { app.find.field });
        ctx.request_repaint();
    }

    if close {
        app.close_find();
    }

    app.find.had_focus = had_focus && !close;
}

fn field(ui: &mut Ui, id: egui::Id, text: &mut String, hint: &str, width: f32) -> Response {
    ui.add_sized(
        Vec2::new(width, ROW),
        egui::TextEdit::singleline(text)
            .id(id)
            .font(theme::mono())
            .hint_text(hint)
            .align(egui::Align2::LEFT_CENTER)
            // Enter goes to a match, and the keyboard stays here.
            .return_key(None)
            .event_filter(egui::EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: true,
                tab: false,
            }),
    )
}

fn toggle(ui: &mut Ui, label: &str, on: bool, tooltip: &str) -> Response {
    let accent = ui.visuals().selection.stroke.color;
    let mut text = RichText::new(label);

    if on {
        text = text.color(accent);
    }

    let button = egui::Button::new(text)
        .fill(if on {
            ui.visuals().selection.bg_fill
        } else {
            Color32::TRANSPARENT
        })
        .stroke(Stroke::new(1.0, if on { accent } else { Color32::TRANSPARENT }))
        .min_size(Vec2::splat(ROW));
    ui.add(button).on_hover_text(tooltip)
}

#[cfg(test)]
mod tests {
    use egui::{Event, Pos2, Rect, Shape};
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::config::TestDir;
    use crate::ui::app::tests::{app_with_table, finish_run};
    use crate::ui::dialogs::Dialog;
    use crate::ui::editor::RunRequest;
    use crate::worker::Command;

    const NONE: Modifiers = Modifiers::NONE;
    const CTRL: Modifiers = Modifiers {
        ctrl: true,
        command: true,
        ..Modifiers::NONE
    };

    /// The part of the window below the top bar, driven by real input.
    struct Window {
        app: App,
        commands: UnboundedReceiver<Command>,
        ctx: egui::Context,
        size: Vec2,
        time: f64,
        /// Every text of the last frame, and where it is.
        texts: Vec<(String, Rect)>,
        /// Where matches are marked.
        marks: Vec<Rect>,
        _temp: TestDir,
    }

    impl Window {
        fn new(sql: &str) -> Self {
            let temp = TestDir::new();
            let (mut app, commands) = app_with_table(&temp);
            app.new_query_tab(sql.into());
            let ctx = egui::Context::default();
            theme::install_fonts(&ctx);
            theme::apply(&ctx, &app.palette);
            let mut window = Self {
                app,
                commands,
                ctx,
                size: Vec2::new(900.0, 700.0),
                time: 0.0,
                texts: Vec::new(),
                marks: Vec::new(),
                _temp: temp,
            };
            window.wait();
            window
        }

        fn frame(&mut self, mut events: Vec<Event>, modifiers: Modifiers) {
            events.insert(0, Event::ModifiersChanged(modifiers));
            self.time += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let app = &mut self.app;
            let mut output = self.ctx.run_ui(input, |ui| {
                app.shortcuts(ui.ctx());
                egui::CentralPanel::default().show(ui, |ui| crate::ui::center(ui, app));
                crate::ui::dialogs::show(ui.ctx(), app);
            });
            output.textures_delta.clear();
            self.texts.clear();
            self.marks.clear();
            let color = self.app.palette.find_match;

            for clipped in &output.shapes {
                collect_texts(&clipped.shape, &mut self.texts);
                collect_marks(&clipped.shape, color, &mut self.marks);
            }
        }

        fn wait(&mut self) {
            for _ in 0..3 {
                self.frame(Vec::new(), NONE);
            }
        }

        fn press(&mut self, modifiers: Modifiers, key: Key) {
            self.frame(
                vec![Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                modifiers,
            );
            self.frame(Vec::new(), NONE);
        }

        fn type_text(&mut self, text: &str) {
            for c in text.chars() {
                self.frame(vec![Event::Text(c.into())], NONE);
            }

            self.frame(Vec::new(), NONE);
        }

        fn click_at(&mut self, pos: Pos2) {
            for pressed in [true, false] {
                self.frame(
                    vec![
                        Event::PointerMoved(pos),
                        Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: NONE,
                        },
                    ],
                    NONE,
                );
            }

            // Not over anything that shows a tooltip.
            self.frame(vec![Event::PointerMoved(Pos2::new(1.0, 1.0))], NONE);
            self.wait();
        }

        /// Where a button of the bar is. The tabs above it have an icon in common.
        fn button(&self, label: &str) -> Rect {
            let place = self
                .texts
                .iter()
                .find(|(text, rect)| text == label && rect.top() > 72.0);
            place.unwrap_or_else(|| panic!("no {label:?}")).1
        }

        fn click(&mut self, label: &str) {
            self.click_at(self.button(label).center());
        }

        /// Runs a query that does not end.
        fn run(&mut self) {
            self.app.run_sql("SELECT 1".into(), 1, false);
            finish_run(&mut self.app);
            self.app.run_sql("SELECT 1".into(), 1, false);
            assert!(self.app.active_tab().unwrap().is_running());
            self.cancelled();
        }

        fn shows(&self, wanted: &str) -> bool {
            self.texts.iter().any(|(text, _)| text == wanted)
        }

        fn editor(&mut self) -> &mut EditorState {
            &mut self.app.active_tab_mut().unwrap().editor
        }

        fn text(&mut self) -> String {
            self.editor().text.clone()
        }

        /// The selected characters: start and end.
        fn selection(&mut self) -> (usize, usize) {
            let (a, b) = self.editor().cursor;
            (a.min(b), a.max(b))
        }

        fn select(&mut self, start: usize, end: usize) {
            let id = self.editor_id();
            let ctx = self.ctx.clone();
            self.editor().cursor = (end, start);
            editor::focus(&ctx, id, self.editor());
            self.wait();
        }

        fn editor_id(&self) -> egui::Id {
            editor_id(self.app.active_tab().unwrap().id)
        }

        fn focused(&self) -> Option<egui::Id> {
            self.ctx.memory(|m| m.focused())
        }

        fn sql(&mut self) -> String {
            self.app.requested_sql(RunRequest::Current).unwrap().0
        }

        /// Whether a cancel was sent since the last call.
        fn cancelled(&mut self) -> bool {
            let mut cancelled = false;

            while let Ok(command) = self.commands.try_recv() {
                cancelled |= matches!(command, Command::Cancel { .. });
            }

            cancelled
        }
    }

    fn collect_texts(shape: &Shape, texts: &mut Vec<(String, Rect)>) {
        match shape {
            Shape::Text(text) => texts.push((text.galley.text().to_owned(), text.visual_bounding_rect())),
            Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect_texts(shape, texts)),
            _ => {}
        }
    }

    fn collect_marks(shape: &Shape, color: Color32, marks: &mut Vec<Rect>) {
        match shape {
            Shape::Rect(rect) if rect.fill == color => marks.push(rect.rect),
            Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect_marks(shape, color, marks)),
            _ => {}
        }
    }

    #[test]
    fn ctrl_f_searches_the_selection() {
        let mut window = Window::new("SELECT é, total\nFROM total");
        window.select(10, 15);
        window.press(CTRL, Key::F);
        assert_eq!(window.app.find.query.text, "total");
        assert_eq!(window.focused(), Some(find_id()));
        assert!(window.shows("1 of 2"));
        assert_eq!(window.selection(), (10, 15));

        // Typing replaces the old search.
        window.type_text("sel");
        assert_eq!(window.app.find.query.text, "sel");

        // Not a selection over two lines.
        window.select(3, 20);
        window.press(CTRL, Key::F);
        assert_eq!(window.app.find.query.text, "sel");
    }

    #[test]
    fn typing_goes_to_the_first_match_from_the_cursor() {
        let mut window = Window::new("é tea, team, tot, team");
        window.select(6, 6);
        window.press(CTRL, Key::F);
        window.type_text("te");
        assert_eq!(window.selection(), (7, 9));
        window.type_text("am");
        assert_eq!(window.selection(), (7, 11), "the same match while it fits");
        assert!(window.shows("1 of 2"));
        window.type_text("x");
        assert!(window.shows("No matches"));
        assert_eq!(window.selection(), (6, 6));
        window.press(NONE, Key::Backspace);
        assert_eq!(window.selection(), (7, 11));
    }

    #[test]
    fn enter_and_f3_go_around() {
        let mut window = Window::new("ab ab ab");
        window.press(CTRL, Key::F);
        window.type_text("ab");
        assert_eq!(window.selection(), (0, 2));

        for (modifiers, key, expected) in [
            (NONE, Key::Enter, (3, 5)),
            (NONE, Key::F3, (6, 8)),
            (NONE, Key::Enter, (0, 2)),
            (Modifiers::SHIFT, Key::Enter, (6, 8)),
            (Modifiers::SHIFT, Key::F3, (3, 5)),
        ] {
            window.press(modifiers, key);
            assert_eq!(window.selection(), expected, "{modifiers:?} {key:?}");
            assert_eq!(window.focused(), Some(find_id()));
        }

        assert!(window.shows("2 of 3"));
        assert_eq!(window.app.find.query.text, "ab");

        // From the editor too, which keeps the keyboard and the selection.
        window.select(0, 0);
        window.press(NONE, Key::F3);
        window.press(NONE, Key::F3);
        assert_eq!(window.selection(), (3, 5));
        assert_eq!(window.focused(), Some(window.editor_id()));

        // Without the bar it does nothing.
        window.press(NONE, Key::Escape);
        window.press(NONE, Key::F3);
        assert_eq!(window.selection(), (3, 5));
    }

    #[test]
    fn case_and_whole_words_are_options() {
        let mut window = Window::new("id ID user_id");
        window.press(CTRL, Key::F);
        window.type_text("id");
        assert!(window.shows("1 of 3"));
        window.click("Aa");
        assert!(window.shows("1 of 2"));
        window.click("W");
        assert!(window.shows("1 of 1"));
        assert_eq!(window.focused(), Some(find_id()));
        window.click("Aa");
        assert!(window.shows("1 of 2"));
    }

    #[test]
    fn replace_changes_only_the_selected_match() {
        let mut window = Window::new("é ab ab ab");
        window.press(CTRL, Key::R);
        window.type_text("ab");
        window.press(NONE, Key::Tab);
        assert_eq!(window.focused(), Some(replace_id()));
        window.type_text("東京x");
        window.press(NONE, Key::Enter);
        assert_eq!(window.text(), "é 東京x ab ab");
        assert_eq!(window.selection(), (6, 8), "the next one");
        assert_eq!(window.focused(), Some(replace_id()));

        // Nothing is selected: only goes to the next.
        window.select(0, 0);
        window.click("Replace");
        assert_eq!(window.text(), "é 東京x ab ab");
        assert_eq!(window.selection(), (6, 8));
        window.click("Replace");
        window.click("Replace");
        assert_eq!(window.text(), "é 東京x 東京x 東京x");
        assert!(window.shows("No matches"));
    }

    #[test]
    fn undo_takes_back_each_replace() {
        let mut window = Window::new("ab ab ab");
        window.select(8, 8);
        window.type_text("!");
        window.press(CTRL, Key::R);
        window.type_text("ab");
        window.press(NONE, Key::Tab);
        window.type_text("x");
        window.press(NONE, Key::Enter);
        window.press(NONE, Key::F3);
        window.press(NONE, Key::Enter);
        assert_eq!(window.text(), "x ab x!");
        window.press(NONE, Key::Escape);
        assert_eq!(window.focused(), Some(window.editor_id()));

        window.press(CTRL, Key::Z);
        assert_eq!(window.text(), "x ab ab!");
        window.press(CTRL, Key::Z);
        assert_eq!(window.text(), "ab ab ab!");
        window.press(CTRL, Key::Z);
        assert_eq!(window.text(), "ab ab ab", "typing just before is its own step");
        window.press(CTRL, Key::Y);
        window.press(CTRL, Key::Y);
        assert_eq!(window.text(), "x ab ab!");
    }

    #[test]
    fn replace_all_is_one_undo_step() {
        let mut window = Window::new("ab é ab ab");
        window.select(6, 6);
        window.editor().error_line = Some(1);
        window.press(CTRL, Key::R);
        window.type_text("ab");
        window.app.find.with = "aba".into();
        window.click("Replace all");
        assert_eq!(window.text(), "aba é aba aba");
        assert_eq!(window.app.toasts.last(), Some("Replaced 3 matches"));
        assert_eq!(window.editor().error_line, None);

        window.press(CTRL, Key::Z);
        assert_eq!(window.text(), "ab é ab ab");
        window.press(CTRL, Key::Y);
        assert_eq!(window.text(), "aba é aba aba");

        // Nothing to replace: nothing happens.
        window.press(CTRL, Key::R);
        window.type_text("none");
        assert!(window.shows("No matches"));
        window.click("Replace all");
        assert_eq!(window.text(), "aba é aba aba");
        assert_eq!(window.focused(), Some(find_id()), "a click on a disabled button");
        window.press(NONE, Key::Escape);
        // egui can count the moved cursor as a step.
        window.press(CTRL, Key::Z);
        window.press(CTRL, Key::Z);
        assert_eq!(window.text(), "ab é ab ab");
    }

    #[test]
    fn a_replace_ends_the_redo_list() {
        let mut window = Window::new("ab");
        window.select(2, 2);
        window.type_text(" cd");
        window.press(CTRL, Key::Z);
        assert_eq!(window.text(), "ab");
        window.press(CTRL, Key::R);
        window.type_text("ab");
        window.app.find.with = "x".into();
        window.click("Replace all");
        window.press(NONE, Key::Escape);
        window.press(CTRL, Key::Y);
        assert_eq!(window.text(), "x");
    }

    #[test]
    fn replace_all_keeps_the_cursor_at_its_words() {
        for (cursor, expected) in [(0, 0), (3, 5), (4, 5), (5, 9), (6, 10)] {
            let mut window = Window::new("ab ab é");
            window.app.find.query.text = "ab".into();
            window.app.find.with = "wxyz".into();
            window.editor().cursor = (cursor, cursor);
            let ctx = window.ctx.clone();
            window.app.replace_all_matches(&ctx);
            assert_eq!(window.text(), "wxyz wxyz é");
            assert_eq!(window.editor().cursor, (expected, expected), "from {cursor}");
        }
    }

    #[test]
    fn escape_closes_the_bar_before_it_cancels_a_query() {
        let mut window = Window::new("SELECT 1");
        window.run();
        window.press(CTRL, Key::F);
        window.type_text("sel");
        window.press(NONE, Key::Escape);
        assert!(!window.app.find.open && !window.cancelled());
        assert_eq!(window.focused(), Some(window.editor_id()));
        assert_eq!(window.selection(), (0, 3));
        window.press(NONE, Key::Escape);
        assert!(window.cancelled());
    }

    #[test]
    fn escape_closes_the_list_then_the_bar() {
        let mut window = Window::new("SELECT 1 ");
        window.run();
        window.press(CTRL, Key::F);
        window.select(9, 9);
        window.type_text("sel");
        assert!(window.editor().completion_open());
        window.press(NONE, Key::Escape);
        assert!(!window.editor().completion_open() && window.app.find.open);
        window.press(NONE, Key::Escape);
        assert!(!window.app.find.open && !window.cancelled());
        window.press(NONE, Key::Escape);
        assert!(window.cancelled());
    }

    #[test]
    fn escape_outside_the_bar_cancels_at_once() {
        let mut window = Window::new("SELECT 1");
        window.run();
        window.press(CTRL, Key::F);
        window.ctx.memory_mut(|m| m.surrender_focus(find_id()));
        window.wait();
        window.press(NONE, Key::Escape);
        assert!(window.app.find.open && window.cancelled());
    }

    #[test]
    fn the_bar_stays_when_the_tab_changes() {
        let mut window = Window::new("ab ab");
        window.press(CTRL, Key::F);
        window.type_text("ab");
        window.app.new_query_tab("x ab ab ab".into());
        window.wait();
        assert!(window.shows("3 matches"));
        window.press(CTRL, Key::F);
        window.press(NONE, Key::Enter);
        assert_eq!(window.selection(), (2, 4));
        window.app.activate(1);
        window.wait();
        assert_eq!(window.selection(), (0, 2));
        assert!(window.shows("1 of 2"));
    }

    #[test]
    fn edits_while_the_bar_is_open_update_the_matches() {
        let mut window = Window::new("ab ");
        window.press(CTRL, Key::F);
        window.type_text("ab");
        window.select(3, 3);
        window.type_text("ab");
        assert!(window.shows("2 matches"));
        // Shorter than the matches of the frame before.
        window.select(0, 5);
        window.press(NONE, Key::Delete);
        assert!(window.shows("No matches"));
    }

    #[test]
    fn ctrl_alt_is_not_ctrl() {
        let mut window = Window::new("ab");
        let ctrl_alt = Modifiers { alt: true, ..CTRL };
        window.press(ctrl_alt, Key::F);
        window.press(ctrl_alt, Key::R);
        assert!(!window.app.find.open);
        window.app.dialogs.push(Dialog::Quit);
        window.press(CTRL, Key::F);
        assert!(!window.app.find.open, "not behind a dialog");
    }

    #[test]
    fn a_replace_in_a_table_tab_counts_as_an_edit() {
        let mut window = Window::new("");
        window.app.activate(0);
        window.wait();
        assert!(window.app.active_tab().unwrap().view_unchanged());
        window.press(CTRL, Key::R);
        window.type_text("users");
        window.app.find.with = "people".into();
        window.click("Replace all");
        assert!(!window.app.active_tab().unwrap().view_unchanged());
    }

    #[test]
    fn running_after_a_find_takes_the_whole_statement() {
        let sql = "DELETE FROM t WHERE id = 1;DELETE FROM t WHERE id = 2";
        let mut window = Window::new(sql);
        window.press(CTRL, Key::F);
        window.type_text("delete from t");
        assert_eq!(window.sql(), "DELETE FROM t WHERE id = 1");

        // Ctrl+Enter runs it, and does not go to the next match first.
        window.press(CTRL, Key::Enter);
        finish_run(&mut window.app);
        assert_eq!(window.selection(), (0, 13));
        assert_eq!(window.app.active_tab().unwrap().last_sql, "DELETE FROM t WHERE id = 1");
        window.press(NONE, Key::Escape);
        assert_eq!(window.sql(), "DELETE FROM t WHERE id = 1");

        // The end of this match touches the next statement.
        window.press(CTRL, Key::F);
        window.type_text("1;");
        assert_eq!(window.sql(), "DELETE FROM t WHERE id = 1");

        // The same words selected by hand run alone.
        window.press(CTRL, Key::F);
        window.type_text("delete from t");
        window.select(20, 20);
        window.select(0, 13);
        assert_eq!(window.sql(), "DELETE FROM t");
    }

    #[test]
    fn a_match_runs_the_same_however_it_was_selected() {
        let mut window = Window::new("DELETE FROM t WHERE a = 1 AND b = 2");
        window.select(0, 25);
        assert_eq!(window.sql(), "DELETE FROM t WHERE a = 1");

        window.press(CTRL, Key::F);
        assert!(window.shows("1 of 1"));
        assert_eq!(window.sql(), "DELETE FROM t WHERE a = 1 AND b = 2");
        window.press(NONE, Key::Enter);
        assert_eq!(window.sql(), "DELETE FROM t WHERE a = 1 AND b = 2");

        // Without the bar it is what the user selected.
        window.press(NONE, Key::Escape);
        assert_eq!(window.selection(), (0, 25));
        assert_eq!(window.sql(), "DELETE FROM t WHERE a = 1");
    }

    #[test]
    fn select_all_is_a_selection_by_the_user() {
        let mut window = Window::new("a;b");
        window.press(CTRL, Key::F);
        window.type_text("a;b");
        assert_eq!(window.sql(), "a");
        window.press(NONE, Key::Escape);
        window.press(CTRL, Key::A);
        assert_eq!(window.selection(), (0, 3));
        assert_eq!(window.sql(), "a;b");
    }

    #[test]
    fn options_search_from_the_cursor_in_the_editor() {
        let mut window = Window::new("SELECT 1; SELECT x; SELECT 3");
        window.press(CTRL, Key::F);
        window.type_text("none");
        window.select(15, 15);
        window.click("Aa");
        assert!(window.shows("No matches"));
        assert_eq!(window.selection(), (15, 15), "nothing found: stays");
        assert_eq!(window.sql(), "SELECT x");

        window.app.find.query.text = "SELECT".into();
        window.select(8, 8);
        window.click("Aa");
        assert_eq!(window.selection(), (10, 16), "not from the place before");
    }

    #[test]
    fn a_dialog_over_the_bar_keeps_the_keyboard() {
        let mut window = Window::new("ab");
        window.press(CTRL, Key::R);
        window.app.dialogs.push(Dialog::RenameTab {
            tab: window.app.active_tab().unwrap().id,
            title: "name".into(),
            focus: false,
        });
        window.size = Vec2::new(900.0, 260.0);
        window.wait();
        let (_, field) = window.texts.iter().find(|(text, _)| text == "name").unwrap();
        let field = field.center();
        let bar = window.ctx.read_response(find_id()).unwrap().rect;
        assert!(
            (bar.top()..bar.top() + 60.0).contains(&field.y),
            "over the bar: {field:?} {bar:?}"
        );
        window.click_at(field);
        window.type_text("x");
        let Some(Dialog::RenameTab { title, .. }) = window.app.dialogs.last() else {
            panic!("closed");
        };
        assert!(title.contains('x'), "{title}");
        assert_eq!(window.app.find.query.text, "");
    }

    #[test]
    fn the_results_get_their_height_back() {
        for tab in [0, 1] {
            let mut window = Window::new("ab");
            window.app.activate(tab);
            window.size = Vec2::new(720.0, 350.0);
            window.wait();
            let editor = window.editor_id();
            let height = |window: &Window| window.ctx.read_response(editor).unwrap().interact_rect.height();
            let before = height(&window);
            window.press(CTRL, Key::R);
            window.wait();
            assert!(height(&window) >= LEAST_SHOWN);
            window.press(NONE, Key::Escape);
            window.wait();
            assert_eq!(height(&window), before, "tab {tab}");
        }
    }

    #[test]
    fn a_large_text_keeps_fewer_undo_steps() {
        for (length, expected) in [(10, 30), (600_000, 20)] {
            let mut window = Window::new(&"a".repeat(length));
            let (ctx, id) = (window.ctx.clone(), window.editor_id());

            for step in 0..30 {
                let text = format!("{step}");
                editor::replace_text(&ctx, id, window.editor(), text, (0, 0));
            }

            let mut undoer = egui::TextEdit::load_state(&ctx, id).unwrap().undoer();
            let mut state = (egui::text::CCursorRange::default(), String::new());
            let mut steps = 0;

            while let Some(before) = undoer.undo(&state).cloned().filter(|before| *before != state) {
                state = before;
                steps += 1;
            }

            assert_eq!(steps, expected, "{length}");
        }
    }

    #[test]
    fn buttons_keep_the_keyboard_in_the_bar() {
        let mut window = Window::new("ab ab ab");
        window.app.activate(0);
        window.wait();
        window.app.active_tab_mut().unwrap().grid.select_for_test(0, 1);
        window.press(CTRL, Key::R);
        window.type_text("e");
        let before = window.selection();
        window.click(icon::ARROW_DOWN);
        assert_ne!(window.selection(), before);
        assert_eq!(window.focused(), Some(find_id()));

        // A click in the other field goes there.
        let find = window.ctx.read_response(find_id()).unwrap().rect;
        let replace = window.ctx.read_response(replace_id()).unwrap().rect;
        window.click_at(replace.center());
        assert_eq!(window.focused(), Some(replace_id()));
        window.click_at(find.center());
        assert_eq!(window.focused(), Some(find_id()));
        // And one beside everything stays.
        window.click_at(Pos2::new(window.size.x - 12.0, find.center().y));
        assert_eq!(window.focused(), Some(find_id()));

        window.press(NONE, Key::Tab);
        window.click(icon::ARROW_UP);
        assert_eq!(window.selection(), before);
        assert_eq!(window.focused(), Some(replace_id()));
        assert!(!window.app.active_tab().unwrap().grid.is_editing());

        window.click(icon::X);
        assert!(!window.app.find.open);
        assert_eq!(window.focused(), Some(window.editor_id()));
        assert_eq!(window.selection(), before);
    }

    #[test]
    fn a_match_far_away_is_shown() {
        let lines = "SELECT 1;\n".repeat(200);
        let mut window = Window::new(&format!("{lines}{}needle", " ".repeat(300)));
        window.press(CTRL, Key::F);
        window.type_text("needle");
        window.wait();
        assert!(window.shows("201"), "its line number");
        // Right of the line numbers, and not cut off.
        let mark = window.marks[0];
        assert!(mark.left() > 45.0 && mark.right() < window.size.x, "{mark:?}");
        assert!((45.0..60.0).contains(&mark.width()), "6 characters: {mark:?}");

        window.press(NONE, Key::Escape);
        window.select(0, 0);
        window.press(CTRL, Key::F);
        window.type_text("select 1");
        window.wait();
        assert!(window.shows("1") && !window.shows("201"));
        assert!(
            window.marks.len() > 5 && window.marks.len() < 60,
            "only the visible ones"
        );
        assert!(window.marks[0].left() > 45.0);
    }

    #[test]
    fn the_editor_keeps_its_place_in_a_small_window() {
        let mut window = Window::new("ab");
        // The smallest window, without the bars that are not drawn here.
        window.size = Vec2::new(460.0, 350.0);

        for tab in [1, 0] {
            window.app.activate(tab);
            window.press(CTRL, Key::R);
            window.wait();
            let editor = window.ctx.read_response(window.editor_id()).unwrap();
            let height = editor.interact_rect.height();
            assert!(height >= LEAST_SHOWN, "{height}");

            for label in ["Replace all", icon::X] {
                let rect = window.button(label);
                assert!(rect.right() <= window.size.x, "{label}: {rect:?}");
            }
        }
    }

    const LEAST_SHOWN: f32 = 72.0;

    #[test]
    fn marked_text_can_be_read() {
        let luminance = |color: Color32| {
            let part = |c: u8| {
                let c = f32::from(c) / 255.0;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * part(color.r()) + 0.7152 * part(color.g()) + 0.0722 * part(color.b())
        };
        let contrast = |a: Color32, b: Color32| {
            let (a, b) = (luminance(a), luminance(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        };

        for palette in [theme::Palette::dark(), theme::Palette::light()] {
            for color in [
                palette.text,
                palette.syntax_keyword,
                palette.syntax_string,
                palette.syntax_number,
                palette.syntax_name,
                palette.syntax_operator,
            ] {
                assert!(contrast(color, palette.find_match) >= 4.5, "{color:?}");
            }

            // Comments are faint on the plain background already.
            assert!(contrast(palette.syntax_comment, palette.find_match) >= 2.8);
            assert!(contrast(palette.find_current, palette.surface) >= 3.0);
        }
    }
}
