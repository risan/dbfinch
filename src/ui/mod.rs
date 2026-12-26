//! The window: stripe, top bar, schema tree, editor tabs, results, status bar.

pub mod app;
pub mod connections;
pub mod dialogs;
pub mod editor;
pub mod files;
pub mod find_bar;
pub mod grid;
pub mod plan;
#[cfg(test)]
mod test_window;
pub mod titlebar;
pub mod tree;
pub mod widgets;
pub mod window_place;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use egui::{Color32, CornerRadius, Key, KeyboardShortcut, Modifiers, RichText, Sense, Stroke, Ui, Vec2};
use egui_phosphor::regular as icon;

use crate::config::EnvTag;
use crate::csv_file::OtherName;
use crate::result::{Capped, is_cut};
use crate::theme::{self, Palette};
use crate::update::State as UpdateState;
use crate::worker::TxAction;
use crate::{csv_file, export};

pub use app::App;
use app::{Answered, Save, SaveKind, SessionState, TabKind, TxMode};
use dialogs::{Dialog, SettingsPage};
use editor::RunRequest;

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.close_while_hidden(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.before_drawing(&ctx);

        let dark = ui.visuals().dark_mode;

        if self.palette.dark != dark {
            self.palette = Palette::for_dark(dark);
        }

        if self.dark_title_bar != Some(dark) {
            titlebar::set_dark(frame, dark);
            self.dark_title_bar = Some(dark);
        }

        let title = self.window_title();

        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }

        let palette = self.palette;
        let stripe = self
            .current_connection()
            .map(|c| connections::connection_color(&palette, c))
            .unwrap_or(palette.env_color(EnvTag::Other));

        egui::Panel::top("stripe")
            .exact_size(theme::STRIPE_HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(stripe))
            .show(ui, |_| {});

        egui::Panel::top("top-bar")
            .exact_size(40.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(16, 0))
                    .stroke(Stroke::new(1.0, palette.border)),
            )
            .show(ui, |ui| top_bar(ui, self));

        egui::Panel::bottom("status-bar")
            .exact_size(26.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(palette.panel)
                    .inner_margin(egui::Margin::symmetric(12, 0))
                    .stroke(Stroke::new(1.0, palette.border)),
            )
            .show(ui, |ui| status_bar(ui, self));

        egui::Panel::left("tree")
            .resizable(true)
            .default_size(260.0)
            .size_range(180.0..=560.0)
            .frame(
                egui::Frame::new()
                    .fill(palette.panel)
                    .stroke(Stroke::new(1.0, palette.border)),
            )
            .show(ui, |ui| {
                // A panel keeps the size of its content: fill it so the size sticks.
                ui.set_min_size(ui.available_size());
                tree::show(ui, self);
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(palette.surface))
            .show(ui, |ui| center(ui, self));

        dialogs::show(&ctx, self);
        self.toasts.draw(&ctx, &palette);

        if self.tabs.iter().any(|t| t.is_running())
            || self
                .meta
                .as_ref()
                .is_some_and(|m| matches!(m.state, SessionState::Opening { .. }))
        {
            // The live timer and spinner; nothing repaints when idle.
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    /// eframe has stored the window by now, and writes the file after this.
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.window_place.keep(storage);
        self.save_state();
        self.save_settings();
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.palette.panel.to_normalized_gamma_f32()
    }
}

impl App {
    /// Takes what happened since the last frame.
    fn before_drawing(&mut self, ctx: &egui::Context) {
        // The grid of a tab in the background is not drawn. This comes first:
        // rows that arrive can drop those of a tab without changes.
        let active = self.active;
        let hidden = self.tabs.iter_mut().enumerate().filter(|(i, _)| *i != active);
        hidden.for_each(|(_, tab)| tab.finish_cell());

        self.handle_events();
        self.follow_update(ctx);
        self.follow_saves(ctx);
        self.follow_files(ctx);
        self.follow_scripts(ctx);

        if ctx.input(|i| i.events.contains(&egui::Event::WindowFocused(true))) {
            self.look_at_files();
        }

        self.guard_close(ctx);
        self.shortcuts(ctx);
    }

    /// A minimized window draws no frames, but its taskbar button can close it.
    /// Then `ui` does not run, so the questions are asked from here.
    fn close_while_hidden(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().visible() != Some(false) || !i.viewport().close_requested()) {
            return;
        }

        self.handle_events();
        self.follow_saves(ctx);

        if self.guard_close(ctx) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    pub fn has_unsaved_work(&self) -> bool {
        self.tabs
            .iter()
            .any(|t| t.in_transaction || t.pending_edits() > 0 || t.exporting().is_some())
    }

    /// Restarts by itself only if the user is still waiting for it and nothing is
    /// open that a restart would break. Otherwise the top bar offers it.
    fn follow_update(&mut self, ctx: &egui::Context) {
        if self.updater.poll()
            && matches!(self.dialogs.last(), Some(Dialog::Update))
            && !self.has_unsaved_work()
            && !self.tabs.iter().any(|t| t.is_running())
        {
            self.restart(ctx);
        }
    }

    fn save_file(&mut self, path: PathBuf, text: String, rows: usize) {
        let repaint = self.repaint.clone();
        self.saves.push(Save {
            file: file_name(&path),
            kind: SaveKind::Csv {
                rows,
                result: csv_file::save(path, text, move || repaint()),
            },
        });
    }

    /// Reports the files that were written since the last frame.
    fn follow_saves(&mut self, ctx: &egui::Context) {
        let mut notices = Vec::new();

        for save in std::mem::take(&mut self.saves) {
            match &save.kind {
                SaveKind::Csv { rows, result } => match result.try_recv() {
                    Err(TryRecvError::Empty) => self.saves.push(save),
                    result => notices.extend(self.finish_csv(&save.file, *rows, result)),
                },
                SaveKind::Tab { id, result } => match result.try_recv() {
                    Err(TryRecvError::Empty) => self.saves.push(save),
                    result => notices.extend(self.finish_save(*id, &save.file, result)),
                },
            }
        }

        let waiting = self.dialogs.iter().position(|d| matches!(d, Dialog::FinishingSaves));

        if let Some(index) = waiting
            && self.saves.is_empty()
        {
            self.dialogs.remove(index);

            // Stay open to show what went wrong.
            if notices.is_empty() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                self.updater.restart.store(false, Ordering::Relaxed);
            }
        }

        self.dialogs.extend(notices);
    }

    fn finish_csv(&mut self, file: &str, rows: usize, result: Result<csv_file::Saved, TryRecvError>) -> Option<Dialog> {
        let rows = format_number(rows);
        // Only good news may disappear by itself.
        let (title, text) = match result {
            Ok(Ok(None)) => {
                self.toasts.show(format!("Saved {rows} rows"));
                return None;
            }
            Ok(Ok(Some(other))) => other_name_text(file, &format!("{rows} rows"), &other),
            Ok(Err(error)) => (format!("Could not save {file}"), error),
            Err(_) => (
                format!("Could not save {file}"),
                "The save stopped unexpectedly.".to_owned(),
            ),
        };
        Some(Dialog::Notice { title, text })
    }

    /// Closes the window like the user would, so unsaved work is still asked about.
    pub fn restart(&self, ctx: &egui::Context) {
        self.updater.restart.store(true, Ordering::Relaxed);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Returns whether the window stays open for a question.
    fn guard_close(&mut self, ctx: &egui::Context) -> bool {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return false;
        }

        self.tabs.iter_mut().for_each(app::Tab::finish_cell);

        // First the files: unsaved work is asked about when they are done.
        let question = if !self.allow_close && !self.saves.is_empty() {
            Dialog::FinishingSaves
        } else if !self.allow_close && self.has_unsaved_work() {
            Dialog::Quit
        } else if !self.lose_text
            && let Some((tabs, error)) = self.text_that_would_be_lost()
        {
            // Unsaved text comes back at the next start, but only if it is stored.
            Dialog::TextNotStored { tabs, error }
        } else {
            return false;
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        let asked = self
            .dialogs
            .last()
            .is_some_and(|d| std::mem::discriminant(d) == std::mem::discriminant(&question));

        if !asked {
            self.dialogs.push(question);
        }

        true
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if !self.dialogs.is_empty() {
            return;
        }

        let shortcut = |key| KeyboardShortcut::new(Modifiers::COMMAND, key);
        let previous = KeyboardShortcut::new(Modifiers::COMMAND | Modifiers::SHIFT, Key::Tab);
        let (previous, new_tab, close_tab, go_to, history, next, refresh, settings, help, escape) =
            ctx.input_mut(|i| {
                (
                    i.consume_shortcut(&previous),
                    i.consume_shortcut(&shortcut(Key::T)),
                    i.consume_shortcut(&shortcut(Key::W)),
                    i.consume_shortcut(&shortcut(Key::P)),
                    i.consume_shortcut(&shortcut(Key::H)),
                    i.consume_shortcut(&shortcut(Key::Tab)),
                    i.consume_key(Modifiers::NONE, Key::F5),
                    i.consume_shortcut(&shortcut(Key::Comma)),
                    i.consume_key(Modifiers::NONE, Key::F1),
                    i.key_pressed(Key::Escape),
                )
            });

        if new_tab {
            self.new_query_tab(String::new());
        }

        if close_tab && !self.tabs.is_empty() {
            self.close_tab(self.active, Answered::Nothing);
        }

        if go_to {
            self.open_go_to_table();
        }

        if history {
            self.dialogs.push(Dialog::History {
                query: String::new(),
                focus: true,
            });
        }

        self.find_shortcuts(ctx);
        self.file_shortcuts(ctx);

        // Ctrl+Alt is not Ctrl: AltGr+L types a letter in Polish.
        if ctx.input_mut(|i| !i.modifiers.alt && i.consume_key(Modifiers::COMMAND, Key::L)) {
            self.explain_current();
        }

        let count = self.tabs.len();

        if next && count > 0 {
            self.activate((self.active + 1) % count);
        }

        if previous && count > 0 {
            self.activate((self.active + count - 1) % count);
        }

        if refresh {
            self.refresh_tree();
        }

        if settings {
            self.dialogs.push(Dialog::Settings(SettingsPage::General));
        }

        if help {
            self.dialogs.push(Dialog::Settings(SettingsPage::Shortcuts));
        }

        // Esc first leaves what is open on top of the running tab.
        let other_use = egui::Popup::is_any_open(ctx)
            || self
                .active_tab()
                .is_some_and(|t| t.editor.completion_open() || t.grid.is_editing());

        if escape
            && !other_use
            && !self.escape_find(ctx)
            && self
                .active_tab()
                .is_some_and(|t| t.is_running() || self.is_applying(t.id))
        {
            self.cancel_active();
        }
    }

    fn file_shortcuts(&mut self, ctx: &egui::Context) {
        let (open, save, save_as, dropped) = ctx.input_mut(|i| {
            // Ctrl+Alt is not Ctrl. Shift first: the other one ignores it.
            let mut letter = |modifiers, key| !i.modifiers.alt && i.consume_key(modifiers, key);
            let save_as = letter(Modifiers::COMMAND | Modifiers::SHIFT, Key::S);
            let save = letter(Modifiers::COMMAND, Key::S);
            let open = letter(Modifiers::COMMAND, Key::O);
            let dropped: Vec<PathBuf> = i.raw.dropped_files.iter().map(|file| file.path().to_owned()).collect();
            (open, save, save_as, dropped)
        });

        for path in dropped {
            self.open_file(&path);
        }

        if open {
            open_files(self);
        }

        if (save || save_as)
            && let Some(tab) = self.active_tab()
        {
            let id = tab.id;

            if tab.kind != TabKind::Query {
                self.toasts.show("Only a query tab can be saved to a file.");
            } else if save_as || !self.save_tab(id) {
                ask_and_save(self, id);
            }
        }
    }

    fn find_shortcuts(&mut self, ctx: &egui::Context) {
        if self.tabs.is_empty() {
            return;
        }

        let open = self.find.open;
        let (find, replace, previous, next) = ctx.input_mut(|i| {
            // Ctrl+Alt is not Ctrl.
            let mut letter = |key| !i.modifiers.alt && i.consume_key(Modifiers::COMMAND, key);
            let (find, replace) = (letter(Key::F), letter(Key::R));
            (
                find,
                replace,
                open && i.consume_key(Modifiers::SHIFT, Key::F3),
                open && i.consume_key(Modifiers::NONE, Key::F3),
            )
        });

        if find || replace {
            self.open_find(ctx, replace);
        }

        if previous {
            self.go_to_match(ctx, false);
        }

        if next {
            self.go_to_match(ctx, true);
        }
    }

    pub fn open_go_to_table(&mut self) {
        // Load every schema so the search covers them all.
        let names: Vec<String> = self
            .cache()
            .map(|c| {
                c.schemas
                    .iter()
                    .filter(|s| s.objects.is_none())
                    .map(|s| s.name.clone())
                    .collect()
            })
            .unwrap_or_default();

        for name in names {
            self.load_schema(&name);
        }

        self.dialogs.push(Dialog::GoToTable {
            query: String::new(),
            selected: 0,
            focus: true,
        });
    }
}

fn top_bar(ui: &mut Ui, app: &mut App) {
    let palette = app.palette;

    ui.horizontal_centered(|ui| {
        ui.add_space(10.0);
        connections::picker(ui, app);

        if let Some(connection) = app.current_connection().cloned() {
            ui.add_space(4.0);
            ui.label(RichText::new("/").color(palette.text_faint));
            database_picker(ui, app);

            if connection.read_only {
                ui.add_space(8.0);
                widgets::badge(ui, "READ-ONLY", palette.text, palette.raised)
                    .on_hover_text("Only plain reads run here. Edit the connection to turn read-only off.");
            }

            if let Some(up) = app.probes.get(&connection.id).copied() {
                ui.add_space(8.0);
                connections::port_dot(ui, &palette, up, &connection);

                if !up {
                    widgets::muted(ui, &palette, "port closed").on_hover_text(&connection.probe_hint);
                }
            }
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if widgets::icon_button(ui, icon::GEAR_SIX, "Settings and shortcuts (Ctrl+,)").clicked() {
                app.dialogs.push(Dialog::Settings(SettingsPage::General));
            }

            if widgets::icon_button(ui, icon::CLOCK_COUNTER_CLOCKWISE, "Query history (Ctrl+H)").clicked() {
                app.dialogs.push(Dialog::History {
                    query: String::new(),
                    focus: true,
                });
            }

            if widgets::icon_button(ui, icon::MAGNIFYING_GLASS, "Go to table (Ctrl+P)").clicked() {
                app.open_go_to_table();
            }

            let update = match &app.updater.state {
                UpdateState::Available(release) | UpdateState::Failed(release, _) => {
                    Some(format!("{} is available", release.version))
                }
                UpdateState::Downloading(_) => Some(format!("Updating, {}%", app.updater.percent())),
                UpdateState::Installed(_) => Some("Restart to update".to_owned()),
                _ => None,
            };

            if let Some(text) = update {
                if ui.button(RichText::new(text).color(palette.accent)).clicked() {
                    app.dialogs.push(Dialog::Update);
                }
                ui.add_space(4.0);
            }

            if let Some(info) = app.meta.as_ref().and_then(|m| m.info.as_ref()) {
                widgets::muted(ui, &palette, &info.product);
            }
        });
    });
}

fn database_picker(ui: &mut Ui, app: &mut App) {
    let current = app.current_database().unwrap_or_default();
    let databases = app.cache().map(|c| c.databases.as_slice()).unwrap_or(&[]);
    // Without a database, the tree of MySQL shows them all. Opening a table goes
    // to its database, so there must be a way back.
    let all = app
        .current_connection()
        .is_some_and(|c| c.engine == crate::config::Engine::MySql && c.database.is_empty());
    let label = match current.as_str() {
        "" if all => "All databases",
        "" => "default",
        name => name,
    };
    let mut chosen = None;

    egui::ComboBox::from_id_salt("database")
        .selected_text(RichText::new(label).font(theme::medium(13.0)))
        .width(150.0)
        .height(420.0)
        .show_ui(ui, |ui| {
            if databases.is_empty() {
                match app.cache().and_then(|c| c.databases_error.as_deref()) {
                    Some(error) => ui.label(RichText::new(error).color(app.palette.error)),
                    None => widgets::muted(ui, &app.palette, "Loading…"),
                };
            }

            if all && ui.selectable_label(current.is_empty(), "All databases").clicked() {
                chosen = Some(String::new());
            }

            for database in databases {
                if ui.selectable_label(*database == current, database).clicked() {
                    chosen = Some(database.clone());
                }
            }
        })
        .response
        .on_hover_text("Database");

    if let Some(database) = chosen.filter(|d| *d != current) {
        app.select_database(database);
    }
}

fn status_bar(ui: &mut Ui, app: &mut App) {
    let palette = app.palette;
    let read_only = app
        .active_tab()
        .and_then(|t| app.connection(&t.connection))
        .is_some_and(|c| c.read_only);

    ui.horizontal_centered(|ui| {
        ui.style_mut().spacing.item_spacing.x = 6.0;
        let dot = || RichText::new("·").color(palette.text_faint);

        let Some(tab) = app.active_tab() else {
            widgets::muted(ui, &palette, "Ready");
            return;
        };

        if let Some(running) = &tab.running {
            ui.add(egui::Spinner::new().size(12.0));
            let connecting = matches!(tab.session_state, SessionState::Opening { .. });
            let what = match &running.export {
                _ if connecting => "Connecting".to_owned(),
                Some(export) if export.progress.draining => {
                    "The file could not be written. Reading the rest to keep your transaction".to_owned()
                }
                Some(export) => format!("Saving {}", export.file),
                None if tab.is_planning() => "Asking for the plan".to_owned(),
                None => "Running".to_owned(),
            };
            let rows = tab.results.last().map(|r| r.table.row_count()).unwrap_or(0);
            let mut text = format!("{what} · {}", format_elapsed(running.started.elapsed()));

            if let Some(export) = &running.export {
                if export.progress.rows > 0 {
                    let done = &export.progress;
                    text.push_str(&format!(
                        " · {} rows · {}",
                        format_number(done.rows as usize),
                        format_size(done.bytes)
                    ));
                }
            } else if rows > 0 && tab.is_loading() {
                text.push_str(&format!(" · {} rows so far", format_number(rows)));
            }

            widgets::muted(ui, &palette, text);
        } else if let Some(exported) = &tab.exported {
            widgets::muted(ui, &palette, exported);
        } else if let Some(summary) = &tab.summary {
            let rows = match summary.capped {
                Some(Capped::RowCap(n)) => format!("{} rows (capped)", format_number(n)),
                Some(Capped::ByteBudget) => format!("{} rows (40 MB limit)", format_number(summary.rows)),
                None => format!(
                    "{} row{}",
                    format_number(summary.rows),
                    if summary.rows == 1 { "" } else { "s" }
                ),
            };

            if let Some(shown) = tab.results.get(tab.active_result).filter(|_| tab.results.len() > 1) {
                let n = shown.table.row_count();
                let label = format!(
                    "Result {}: {} row{}",
                    tab.active_result + 1,
                    format_number(n),
                    if n == 1 { "" } else { "s" }
                );
                widgets::muted(ui, &palette, label);
                ui.label(dot());
            } else if !tab.results.is_empty() {
                widgets::muted(ui, &palette, rows);
                ui.label(dot());
            }

            if let Some(affected) = summary.affected {
                widgets::muted(ui, &palette, format!("{} affected", format_number(affected as usize)));
                ui.label(dot());
            }

            widgets::muted(ui, &palette, format_elapsed(summary.elapsed));
        } else {
            widgets::muted(ui, &palette, "Ready");
        }

        if !read_only && tab.kind == TabKind::Query {
            ui.label(dot());
            widgets::muted(
                ui,
                &palette,
                match tab.tx_mode {
                    TxMode::Auto => "Auto-commit",
                    TxMode::Manual => "Manual commit",
                },
            );
        }

        if tab.in_transaction {
            ui.label(dot());
            ui.label(RichText::new("Uncommitted changes").color(palette.env_color(EnvTag::Staging)));
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(connection) = app.connection(&tab.connection) {
                widgets::muted(ui, &palette, format!("{} / {}", connection.name, tab.database));
            }
        });
    });
}

fn format_elapsed(elapsed: Duration) -> String {
    let ms = elapsed.as_millis();

    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.2} s", elapsed.as_secs_f64())
    } else {
        format!("{}m {:02}s", ms / 60_000, (ms / 1000) % 60)
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Title and text when the chosen file could not be replaced.
fn other_name_text(file: &str, saved: &str, other: &OtherName) -> (String, String) {
    (
        format!("Saved as {}", other.name),
        format!(
            "{file} could not be replaced, so it still has its old rows. \
             The new file is {} in the same folder. It has {saved}.\n\n{}",
            other.name, other.reason
        ),
    )
}

fn saved_text(rows: u64, bytes: u64) -> String {
    format!(
        "{} row{} ({})",
        format_number(rows as usize),
        if rows == 1 { "" } else { "s" },
        format_size(bytes)
    )
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];

    if bytes < 1024 {
        return format!("{bytes} bytes");
    }

    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;

    // Below what would round up to 1024.
    while size >= 1023.95 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }

    format!("{size:.1} {}", UNITS[unit])
}

pub fn format_number(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();

    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }

        out.push(c);
    }

    out
}

const LEAST_EDITOR_HEIGHT: f32 = 80.0;

fn center(ui: &mut Ui, app: &mut App) {
    let palette = app.palette;

    egui::Panel::top("tab-bar")
        .exact_size(36.0)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(palette.panel)
                .inner_margin(egui::Margin::symmetric(6, 0))
                .stroke(Stroke::new(1.0, palette.border)),
        )
        .show(ui, |ui| tab_bar(ui, app));

    if app.connections.is_empty() && app.tabs.iter().all(|t| t.editor.text.trim().is_empty()) {
        if widgets::empty_state(
            ui,
            &palette,
            icon::PLUGS_CONNECTED,
            "Connect to SQL Server, PostgreSQL or MySQL to get started.",
            Some("Add connection"),
        ) {
            app.add_connection();
        }

        return;
    }

    if app.tabs.is_empty() {
        let text = if app.current.is_some() {
            "No tab open"
        } else {
            "Pick a connection on the left to start"
        };

        if widgets::empty_state(ui, &palette, icon::NOTE_PENCIL, text, Some("New query  (Ctrl+T)")) {
            app.new_query_tab(String::new());
        }

        return;
    }

    let index = app.active.min(app.tabs.len() - 1);
    app.active = index;

    egui::Panel::top("toolbar")
        .exact_size(36.0)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(palette.surface)
                .inner_margin(egui::Margin::symmetric(8, 0))
                .stroke(Stroke::new(1.0, palette.border)),
        )
        .show(ui, |ui| toolbar(ui, app, index));

    find_bar::begin(ui, app, index);

    if app.find.open {
        egui::Panel::top("find")
            .exact_size(app.find.height())
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(palette.panel)
                    .stroke(Stroke::new(1.0, palette.border)),
            )
            .show(ui, |ui| find_bar::show(ui, app, index));
    }

    let notice = file_line(ui, app, index);

    // A table tab is about its rows: its one-line query needs little room.
    let (panel, share, kind) = match app.tabs[index].kind {
        TabKind::Query => ("results", 0.55, 0),
        TabKind::Table { .. } => ("table-rows", 0.85, 1),
    };
    let height = (ui.available_height() * share).max(320.0);
    let height = app.results_height[kind].unwrap_or(height);
    // In a small window the bars take their room from the results, not from the editor.
    let most = (ui.available_height() - LEAST_EDITOR_HEIGHT).clamp(40.0, 2000.0);
    let limited = (app.find.open || notice) && height > most;
    let range = if limited {
        most.min(120.0)..=most
    } else if app.results_limited[kind] {
        // The bars are gone: for one frame only the old height, which the panel keeps.
        height..=height
    } else {
        120.0..=2000.0
    };
    app.results_limited[kind] = limited;
    let shown = egui::Panel::bottom(panel)
        .resizable(true)
        .default_size(height)
        .size_range(range)
        .frame(
            egui::Frame::new()
                .fill(palette.surface)
                .stroke(Stroke::new(1.0, palette.border)),
        )
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            results(ui, app, index);
        });

    if !limited {
        app.results_height[kind] = Some(shown.response.rect.height());
    }

    let engine = app
        .connection(&app.tabs[index].connection)
        .map(|c| c.engine)
        .unwrap_or(crate::config::Engine::Postgres);
    let key = (app.tabs[index].connection.clone(), app.tabs[index].database.clone());
    let source = app.caches.get_mut(&key).map(|c| c.completion()).unwrap_or_default();
    let tab = &mut app.tabs[index];
    let id = find_bar::editor_id(tab.id);
    let marks = app.find.marks(&tab.editor);
    let output = editor::show(ui, id, &mut tab.editor, &palette, engine, &source, marks);

    if output.changed {
        tab.editor.error_line = None;
        tab.text_changed();

        // The marks are those of the text before.
        if app.find.open {
            ui.ctx().request_repaint();
        }
    }

    if let Some(request) = output.run {
        app.run_request(request);
    }
}

/// The toolbar shows icons without their labels below this width.
const SMALL_TOOLBAR: f32 = 820.0;

/// A line above the editor about the file of the tab. Returns whether there is one.
fn file_line(ui: &mut Ui, app: &mut App, index: usize) -> bool {
    let palette = app.palette;
    let tab = &app.tabs[index];
    let id = tab.id;
    let Some(file) = &tab.file else {
        return false;
    };
    let changed = file.changed_on_disk.is_some();

    if !changed && !file.from_ansi {
        return false;
    }

    egui::Panel::top("file-line")
        .exact_size(32.0)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(palette.panel)
                .inner_margin(egui::Margin::symmetric(8, 0))
                .stroke(Stroke::new(1.0, palette.border)),
        )
        .show(ui, |ui| {
            // The buttons first, so that a narrow window cuts the text.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let text = if changed {
                    if ui.button("Keep this text").clicked() {
                        app.keep_text(id);
                    }

                    if ui
                        .button("Reload")
                        .on_hover_text("Ctrl+Z brings this text back")
                        .clicked()
                    {
                        app.reload_file(id);
                    }

                    "This file changed on disk."
                } else {
                    if ui.button("OK").clicked()
                        && let Some(file) = &mut app.tabs[index].file
                    {
                        file.from_ansi = false;
                    }

                    "This file is not UTF-8, so it was read in the old Windows encoding. Saving it makes it UTF-8."
                };

                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.label(RichText::new(icon::WARNING).color(palette.env_color(EnvTag::Staging)));
                    ui.add(egui::Label::new(text).truncate());
                });
            });
        });
    true
}

/// The room for the two buttons after the tabs.
const TAB_BAR_BUTTONS: f32 = 64.0;

fn tab_bar(ui: &mut Ui, app: &mut App) {
    let palette = app.palette;
    let mut activate = None;
    let mut close = None;
    let mut close_others = None;
    let mut rename = None;
    let mut save = None;
    let mut open = false;

    // Only when another tab becomes the active one, or it no longer fits: the
    // wheel can move the bar away.
    let shown = egui::Id::unique("tab shown in the bar");
    let room = ui.available_width() as u32;
    let active = app
        .active_tab()
        .map(|tab| (tab.id, tab.title.clone(), tab.has_unsaved_file(), room));
    let moved = ui.data(|data| data.get_temp(shown)).as_ref() != Some(&active);
    ui.data_mut(|data| data.insert_temp(shown, active));

    ui.horizontal_centered(|ui| {
        ui.style_mut().spacing.item_spacing.x = 2.0;
        ui.style_mut().always_scroll_the_only_direction = true;

        egui::ScrollArea::horizontal()
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .max_width((ui.available_width() - TAB_BAR_BUTTONS).max(0.0))
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    for (index, tab) in app.tabs.iter().enumerate() {
                        let color = app
                            .connection(&tab.connection)
                            .map(|c| connections::connection_color(&palette, c))
                            .unwrap_or(palette.text_faint);
                        let (response, closed) = tab_chip(ui, &palette, tab, index == app.active, color);

                        if index == app.active && moved {
                            response.scroll_to_me(None);
                        }

                        response.context_menu(|ui| {
                            if tab.kind == TabKind::Query {
                                if ui.add(egui::Button::new("Save").shortcut_text("Ctrl+S")).clicked() {
                                    save = Some((tab.id, false));
                                    ui.close();
                                }

                                if ui
                                    .add(egui::Button::new("Save as…").shortcut_text("Ctrl+Shift+S"))
                                    .clicked()
                                {
                                    save = Some((tab.id, true));
                                    ui.close();
                                }

                                ui.separator();
                            }

                            // A tab with a file has the name of the file.
                            if tab.kind == TabKind::Query && tab.file.is_none() && ui.button("Rename…").clicked() {
                                rename = Some(Dialog::RenameTab {
                                    tab: tab.id,
                                    title: tab.title.clone(),
                                    focus: true,
                                });
                                ui.close();
                            }

                            if ui.add(egui::Button::new("Close").shortcut_text("Ctrl+W")).clicked() {
                                close = Some(index);
                                ui.close();
                            }

                            if ui
                                .add_enabled(app.tabs.len() > 1, egui::Button::new("Close other tabs"))
                                .clicked()
                            {
                                close_others = Some(tab.id);
                                ui.close();
                            }
                        });

                        if response.clicked() {
                            activate = Some(index);
                        }

                        if closed {
                            close = Some(index);
                        }
                    }
                });
            });

        if widgets::icon_button(ui, icon::PLUS, "New query tab (Ctrl+T)").clicked() {
            activate = Some(usize::MAX);
        }

        open = widgets::icon_button(ui, icon::FOLDER_OPEN, "Open .sql files (Ctrl+O)").clicked();
    });

    app.dialogs.extend(rename);

    if open {
        open_files(app);
    }

    if let Some((id, as_new)) = save
        && (as_new || !app.save_tab(id))
    {
        ask_and_save(app, id);
    }

    if let Some(id) = close_others {
        app.close_other_tabs(id);
    } else if let Some(index) = close {
        app.close_tab(index, Answered::Nothing);
    } else if activate == Some(usize::MAX) {
        app.new_query_tab(String::new());
    } else if let Some(index) = activate {
        app.activate(index);
    }
}

fn tab_chip(ui: &mut Ui, palette: &Palette, tab: &app::Tab, active: bool, color: Color32) -> (egui::Response, bool) {
    let glyph = match tab.kind {
        TabKind::Query => "",
        TabKind::Table { .. } => icon::TABLE,
    };
    let font = egui::FontId::proportional(theme::UI_SIZE);
    let text_color = if active { palette.text } else { palette.text_muted };
    let label = if glyph.is_empty() {
        tab.title.clone()
    } else {
        format!("{glyph} {}", tab.title)
    };
    let galley = ui.painter().layout_no_wrap(label, font, text_color);
    let unsaved = tab.has_unsaved_file();
    let dot = if unsaved { 12.0 } else { 0.0 };
    let width = 12.0 + 10.0 + galley.size().x + dot + 8.0 + 18.0 + 6.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 30.0), Sense::click());
    let painter = ui.painter();

    if active {
        painter.rect_filled(
            rect,
            CornerRadius {
                nw: 6,
                ne: 6,
                sw: 0,
                se: 0,
            },
            palette.surface,
        );
        painter.hline(rect.x_range(), rect.bottom() - 1.0, Stroke::new(2.0, palette.accent));
    } else if response.hovered() {
        painter.rect_filled(
            rect,
            CornerRadius {
                nw: 6,
                ne: 6,
                sw: 0,
                se: 0,
            },
            palette.hover,
        );
    }

    let y = rect.center().y;
    painter.circle_filled(egui::pos2(rect.left() + 14.0, y), 3.5, color);

    // After the name, as in "report.sql •".
    if unsaved {
        let x = rect.left() + 24.0 + galley.size().x + 8.0;
        painter.circle_filled(egui::pos2(x, y), 3.0, palette.text_muted);
    }

    painter.galley(
        egui::pos2(rect.left() + 24.0, y - galley.size().y / 2.0),
        galley,
        text_color,
    );

    let close_rect = egui::Rect::from_center_size(egui::pos2(rect.right() - 15.0, y), Vec2::splat(18.0));
    let close = ui.interact(close_rect, response.id.with("close"), Sense::click());

    if tab.in_transaction {
        painter.circle_filled(close_rect.center(), 3.5, palette.env_color(EnvTag::Staging));
    } else if tab.is_running() {
        painter.text(
            close_rect.center(),
            egui::Align2::CENTER_CENTER,
            icon::CIRCLE_NOTCH,
            egui::FontId::proportional(12.0),
            palette.accent,
        );
    }

    if (active || response.hovered() || close.hovered()) && !tab.in_transaction && !tab.is_running() {
        if close.hovered() {
            painter.rect_filled(close_rect, 4.0, palette.pressed);
        }

        painter.text(
            close_rect.center(),
            egui::Align2::CENTER_CENTER,
            icon::X,
            egui::FontId::proportional(11.0),
            palette.text_muted,
        );
    }

    let close = close.on_hover_text("Close (Ctrl+W)");
    let response = response.on_hover_text(match &tab.kind {
        TabKind::Query => match &tab.file {
            Some(file) if file.unsaved => format!("{}\nNot saved yet", file.path.display()),
            Some(file) => file.path.display().to_string(),
            None => tab.title.clone(),
        },
        TabKind::Table { schema, table } => format!("{schema}.{table}"),
    });

    let closed = close.clicked() || response.middle_clicked();
    (response, closed)
}

fn toolbar(ui: &mut Ui, app: &mut App, index: usize) {
    let palette = app.palette;
    let connection = app.connection(&app.tabs[index].connection);
    let connected = connection.is_some();
    let read_only = connection.is_none_or(|c| c.read_only);
    let tab_id = app.tabs[index].id;

    // In a small window Commit and Rollback need the room of these labels.
    let small = ui.available_width() < SMALL_TOOLBAR;
    let tool = |ui: &mut Ui, icon: &str, label: &str, tooltip: &str| {
        if small {
            widgets::icon_button(ui, icon, &format!("{label}: {tooltip}"))
        } else {
            widgets::tool_button(ui, icon, label, tooltip)
        }
    };

    ui.horizontal_centered(|ui| {
        let running = app.tabs[index].is_running();
        let applying = app.is_applying(tab_id);

        if running || applying {
            let cancel = egui::Button::new(RichText::new(format!("{}  Cancel", icon::STOP)).color(Color32::WHITE))
                .fill(palette.env_color(EnvTag::Prod))
                .corner_radius(CornerRadius::same(theme::RADIUS))
                .min_size(Vec2::new(0.0, 26.0));

            let tooltip = if applying {
                "Stop, and save none of the changes (Esc)"
            } else {
                "Stop the query (Esc)"
            };

            if ui.add(cancel).on_hover_text(tooltip).clicked() {
                app.cancel_active();
            }

            ui.add(egui::Spinner::new().size(14.0));

            if let Some(running) = &app.tabs[index].running {
                widgets::muted(ui, &palette, format_elapsed(running.started.elapsed()));
            }
        } else {
            let run = egui::Button::new(RichText::new(format!("{}  Run", icon::PLAY)).color(Color32::WHITE))
                .fill(palette.accent)
                .corner_radius(CornerRadius::same(theme::RADIUS))
                .min_size(Vec2::new(0.0, 26.0));

            if ui
                .add_enabled(connected, run)
                .on_hover_text("Run the selection, or the statement under the cursor (Ctrl+Enter)")
                .clicked()
            {
                app.run_request(RunRequest::Current);
            }

            if tool(
                ui,
                icon::FAST_FORWARD,
                "Run all",
                "Run the whole tab (Ctrl+Shift+Enter)",
            )
            .clicked()
            {
                app.run_request(RunRequest::All);
            }

            let blocked = app.plan_blocked(index);
            let plan = ui.add_enabled_ui(blocked.is_none(), |ui| {
                tool(
                    ui,
                    icon::TREE_STRUCTURE,
                    "Plan",
                    "Show how the server would run the selection, or the statement under the cursor, without running it \
                     (Ctrl+L)",
                )
                .on_disabled_hover_text(blocked.unwrap_or_default())
                .clicked()
            });

            if plan.inner {
                app.explain_current();
            }

            if tool(
                ui,
                icon::FILE_CSV,
                "Run to CSV…",
                "Run the selection, or the statement under the cursor, and save all its rows to a file",
            )
            .clicked()
            {
                run_to_csv(app);
            }
        }

        if !connected {
            widgets::muted(ui, &palette, "No connection: pick one on the left or in the top bar.");
        }

        let tab = &mut app.tabs[index];

        // They cannot be changed in a transaction, so then a small window hides them.
        if !read_only && tab.kind == TabKind::Query && !(small && tab.in_transaction) {
            ui.separator();
            let locked = tab.in_transaction || running;
            ui.add_enabled_ui(!locked, |ui| {
                ui.selectable_value(&mut tab.tx_mode, TxMode::Auto, "Auto-commit")
                    .on_hover_text("Each statement commits on its own")
                    .on_disabled_hover_text("Commit or roll back first");
                ui.selectable_value(&mut tab.tx_mode, TxMode::Manual, "Manual")
                    .on_hover_text("Changes wait for Commit or Rollback")
                    .on_disabled_hover_text("Commit or roll back first");
            });
        }

        // Shown whenever a transaction is open, even one typed as BEGIN.
        if tab.in_transaction {
            ui.separator();
            ui.add_space(4.0);
            let badge = |ui: &mut Ui| {
                widgets::badge(ui, "UNCOMMITTED", Color32::BLACK, palette.env_color(EnvTag::Staging));
            };

            if !small {
                badge(ui);
            }

            if ui
                .add_enabled(!running, egui::Button::new(format!("{}  Commit", icon::CHECK)))
                .clicked()
            {
                app.end_transaction(tab_id, TxAction::Commit);
            }

            if ui
                .add_enabled(
                    !running,
                    egui::Button::new(format!("{}  Rollback", icon::ARROW_COUNTER_CLOCKWISE)),
                )
                .clicked()
            {
                app.end_transaction(tab_id, TxAction::Rollback);
            }

            // The buttons matter more, so the badge is what a small window cuts.
            if small {
                badge(ui);
            }
        }

        if let TabKind::Table { .. } = app.tabs[index].kind {
            ui.separator();
            table_edit_controls(ui, app, index);
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let SessionState::Failed(_) = app.tabs[index].session_state
                && widgets::tool_button(ui, icon::PLUGS_CONNECTED, "Reconnect", "Open the connection again").clicked()
            {
                app.reconnect_tab(tab_id);
            }
        });
    });
}

fn table_edit_controls(ui: &mut Ui, app: &mut App, index: usize) {
    let palette = app.palette;
    let prod = app
        .connection(&app.tabs[index].connection)
        .is_some_and(|c| c.env == EnvTag::Prod);
    let (locked, applying) = (app.edits_locked(index), app.is_applying(app.tabs[index].id));
    const PLAN_HIDES: &str = "The plan hides the rows. Click the result above it first.";
    let old_rows = app.tabs[index].connection_changed();
    let wait = if applying {
        "Wait until your changes are applied"
    } else {
        "New rows are on their way"
    };
    let tab = &mut app.tabs[index];
    let table = tab.results.first().map(|result| &result.table);
    // The buttons are drawn before the grid, which has not ended an open cell yet.
    let finish_cell = |grid: &mut grid::GridState, edit: &mut grid::TableEdit| {
        if let Some(table) = table {
            grid.finish_edit(table, Some(edit));
        }
    };

    let Some(edit) = tab.edit.as_mut() else {
        if let Some(note) = &tab.edit_note {
            ui.label(RichText::new(icon::LOCK_SIMPLE).color(palette.text_faint));
            widgets::muted(ui, &palette, note);
        }

        return;
    };

    // They work on the rows, which a plan can hide.
    let rows_shown = tab.plan.as_ref().is_none_or(|plan| !plan.shown);
    let add = ui.add_enabled_ui(rows_shown && !locked, |ui| {
        widgets::tool_button(ui, icon::PLUS, "Add row", "Add a new row (sent on Apply)")
            .on_disabled_hover_text(if locked { wait } else { PLAN_HIDES })
    });

    if add.inner.clicked() {
        finish_cell(&mut tab.grid, edit);
        edit.added.push(BTreeMap::new());
        let rows = tab.results.first().map(|r| r.table.row_count()).unwrap_or(0) + edit.added.len() - 1;
        tab.grid.scroll_to_row(rows);
    }

    let rows = tab.grid.selected_rows();

    if ui
        .add_enabled(
            rows.is_some() && rows_shown && !locked,
            egui::Button::new(format!("{}  Delete row", icon::TRASH)).frame(false),
        )
        .on_hover_text("Mark the selected rows for deletion (sent on Apply)")
        .on_disabled_hover_text(if locked {
            wait
        } else if !rows_shown {
            PLAN_HIDES
        } else {
            "Select the rows first"
        })
        .clicked()
        && let Some(rows) = rows
    {
        // First, because this can take a new row away and move the others.
        finish_cell(&mut tab.grid, edit);
        let table_rows = tab.results.first().map(|r| r.table.row_count()).unwrap_or(0);
        edit.toggle_delete(rows, table_rows);
    }

    let pending = edit.pending();

    if pending > 0 {
        ui.separator();
        let label = if applying {
            "Applying…".to_owned()
        } else {
            format!("Apply ({pending})")
        };
        let apply = egui::Button::new(RichText::new(label).color(Color32::WHITE))
            .fill(palette.accent)
            .corner_radius(CornerRadius::same(theme::RADIUS))
            .min_size(Vec2::new(0.0, 26.0));

        if ui
            .add_enabled(tab.running.is_none() && !locked, apply)
            .on_hover_text("Preview the SQL, then run it in one transaction")
            .on_disabled_hover_text(if locked { wait } else { "Wait until the tab is ready" })
            .clicked()
            && let Some(result) = tab.results.first()
        {
            finish_cell(&mut tab.grid, edit);

            if old_rows {
                app.toasts.show(app::OLD_ROWS);
                return;
            }

            let pending = edit.pending();

            // The open cell took back the only change.
            if pending == 0 {
                return;
            }

            let statements = crate::editsql::apply_statements(&edit.target, &edit.row_edits(&result.table));
            let preview = crate::editsql::preview(&statements);
            let tab_id = tab.id;
            app.dialogs.push(Dialog::ApplyPreview {
                tab: tab_id,
                preview,
                statements,
                count: pending,
                prod,
            });
            return;
        }

        if ui
            .add_enabled(!locked, egui::Button::new(format!("{}  Revert", icon::ARROW_U_UP_LEFT)))
            .on_hover_text("Drop the pending changes")
            .on_disabled_hover_text(wait)
            .clicked()
        {
            finish_cell(&mut tab.grid, edit);
            edit.clear();
        }
    } else {
        widgets::muted(ui, &palette, "Double-click a cell to edit");
    }
}

fn results(ui: &mut Ui, app: &mut App, index: usize) {
    let palette = app.palette;
    let plan_shown = app.tabs[index].plan.as_ref().is_some_and(|plan| plan.shown);

    // Error panel: the full server message, no modal boxes.
    if let Some(error) = app.tabs[index].error.clone().filter(|_| !plan_shown) {
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(8, 8))
            .show(ui, |ui| {
                let tab = &app.tabs[index];
                if error.unreachable
                    && matches!(&tab.session_state, SessionState::Failed(failure) if failure.unreachable)
                {
                    let tab_id = tab.id;
                    let (reconnect, copied_hint) =
                        connections::connection_failure(ui, &palette, app.connection(&tab.connection), &error);
                    if copied_hint {
                        app.toasts.show("Recovery hint copied");
                    }
                    if reconnect {
                        app.reconnect_tab(tab_id);
                    }
                    return;
                }

                connections::error_box(ui, &palette, &error.message);

                if error.lost {
                    ui.horizontal(|ui| {
                        if widgets::primary_button(ui, &palette, "Reconnect").clicked() {
                            let tab_id = app.tabs[index].id;
                            app.reconnect_tab(tab_id);
                        }

                        widgets::muted(ui, &palette, "The connection was lost.");
                    });
                }
            });
    }

    let tab = &app.tabs[index];
    let has_messages = !tab.messages.is_empty();
    let result_count = tab.results.len();

    // Result tabs.
    let mut selected = tab.active_result;
    let mut toggle_value = false;
    let mut show_more = None;
    let mut show_plan = plan_shown;

    if result_count > 0 || has_messages || tab.plan.is_some() {
        ui.add_space(3.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.style_mut().spacing.item_spacing.x = 2.0;

            for (i, result) in tab.results.iter().enumerate() {
                let label = format!("Result {} · {}", i + 1, format_number(result.table.row_count()));

                if ui.selectable_label(!plan_shown && selected == i, label).clicked() {
                    selected = i;
                    show_plan = false;
                }
            }

            if has_messages
                && ui
                    .selectable_label(
                        !plan_shown && selected == result_count,
                        format!("Messages ({})", tab.messages.len()),
                    )
                    .clicked()
            {
                selected = result_count;
                show_plan = false;
            }

            // Without this, nothing leads back from the plan to the error.
            let only_error = tab.error.is_some() && result_count == 0 && !has_messages;

            if only_error && ui.selectable_label(!plan_shown, "Error").clicked() {
                show_plan = false;
            }

            if tab.plan.is_some() && ui.selectable_label(plan_shown, "Plan").clicked() {
                show_plan = true;
            }

            // What follows is about the rows.
            if plan_shown {
                return;
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(6.0);

                if selected < result_count
                    && widgets::icon_button(
                        ui,
                        icon::SIDEBAR_SIMPLE,
                        "Value panel: the full value of the selected cell",
                    )
                    .clicked()
                {
                    toggle_value = true;
                }

                if let Some(result) = tab.results.get(selected)
                    && let Some(capped) = result.capped
                {
                    let text = match capped {
                        Capped::RowCap(n) => format!("Stopped at {} rows (row limit)", format_number(n)),
                        Capped::ByteBudget => "Stopped at the 40 MB limit".to_owned(),
                    };
                    ui.label(RichText::new(text).color(palette.env_color(EnvTag::Staging)))
                        .on_hover_text("The query was stopped so it holds no locks. Raise the row limit in Settings.");
                } else if selected == 0
                    && tab.view_unchanged()
                    && !tab.is_running()
                    && tab
                        .results
                        .first()
                        .is_some_and(|r| r.table.row_count() == tab.view.limit)
                {
                    let more = (tab.view.limit * 10).min(crate::config::MAX_ROW_CAP);

                    if more > tab.view.limit && ui.button(format!("Show {}", format_number(more))).clicked() {
                        show_more = Some(more);
                    }

                    ui.add_space(6.0);

                    widgets::muted(ui, &palette, format!("First {} rows", format_number(tab.view.limit)));
                }
            });
        });
        widgets::hairline(ui, &palette);
    }

    if let Some(limit) = show_more {
        app.change_table_view(index, |view| view.limit = limit);
        return;
    }

    if show_plan != plan_shown || selected != app.tabs[index].active_result {
        app.tabs[index].finish_cell();
    }

    if let Some(plan) = &mut app.tabs[index].plan {
        plan.shown = show_plan;
    }

    if !show_plan && filter_bar(ui, app, index) {
        return;
    }

    let tab = &mut app.tabs[index];
    let selected = selected.min(result_count.max(1) - if has_messages { 0 } else { 1 });

    if selected != tab.active_result {
        // The selection and widths belong to the result set they were made on.
        tab.grid.reset();
        tab.active_result = selected;
    }

    if toggle_value {
        tab.show_value_panel = !tab.show_value_panel;
    }

    if show_plan && let Some(plan) = &mut tab.plan {
        let tab_id = tab.id;
        // Most answers are faster, and would only make the view flicker.
        let slow = |r: &app::Running| r.plan.is_some() && r.started.elapsed().as_millis() > 200;
        let waiting = tab.running.as_ref().is_some_and(slow);

        match plan::show(ui, tab_id, plan, waiting, &palette) {
            Some(plan::PlanAction::Copy(text, done)) => {
                ui.ctx().copy_text(text);
                app.toasts.show(done);
            }
            Some(plan::PlanAction::Reconnect) => app.reconnect_tab(tab_id),
            None => {}
        }

        return;
    }

    if tab.evicted {
        if widgets::empty_state(
            ui,
            &palette,
            icon::RECYCLE,
            "Rows were dropped to keep memory low.",
            Some("Run again to see rows"),
        ) {
            app.run_again(index);
        }

        return;
    }

    if result_count == 0 && !has_messages {
        if tab.is_running() {
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.add(egui::Spinner::new().size(22.0));
                ui.add_space(8.0);
                let text = match tab.exporting() {
                    Some(export) => format!("Saving the rows to {}…", export.file),
                    None if tab.is_planning() => "Waiting for the plan…".to_owned(),
                    None => "Waiting for the first rows…".to_owned(),
                };
                widgets::muted(ui, &palette, text);
            });
        } else if tab.error.is_none() {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() / 2.0 - 30.0).max(12.0));
                widgets::muted(ui, &palette, "Results show here.");
                widgets::muted(ui, &palette, "Ctrl+Enter runs the statement under the cursor.");
            });
        }

        return;
    }

    if tab.active_result >= result_count {
        messages(ui, &palette, &tab.messages);
        return;
    }

    if tab.show_value_panel {
        value_panel(ui, app, index);
    }

    let engine = app
        .connection(&app.tabs[index].connection)
        .map(|c| c.engine)
        .unwrap_or(crate::config::Engine::Postgres);
    let table_name = match &app.tabs[index].kind {
        TabKind::Table { schema, table } => app::qualified_name(engine, schema, table),
        TabKind::Query => app.tabs[index]
            .source_table
            .clone()
            .unwrap_or_else(|| "table_name".to_owned()),
    };
    let export_blocked = app.export_blocked(index);
    let tab = &app.tabs[index];
    let foreign_keys = match &tab.kind {
        TabKind::Table { schema, table } => {
            let cache = app.caches.get(&(tab.connection.clone(), tab.database.clone()));
            cache.map_or(&[][..], |cache| cache.foreign_keys_of(schema, table))
        }
        TabKind::Query => &[],
    };
    let locked = app.edits_locked(index);
    let tab = &mut app.tabs[index];
    let result_index = tab.active_result;
    let editable = result_index == 0;
    let id = egui::Id::unique(("grid", tab.id, result_index));
    let result = &tab.results[result_index];
    let view = (editable && !tab.is_running() && tab.view_unchanged()).then_some(&tab.view);
    let links = match view {
        Some(_) if !tab.connection_changed() => grid::links(&result.table.columns, foreign_keys),
        _ => Vec::new(),
    };
    let mut input = grid::GridInput {
        view,
        links,
        table: &result.table,
        edit: if editable { tab.edit.as_mut() } else { None },
        locked,
        engine,
        table_name,
        export_blocked,
    };
    let actions = grid::show(ui, id, &mut tab.grid, &mut input, &palette);
    let tab_id = tab.id;

    for action in actions {
        match action {
            grid::GridAction::Toast(text) => app.toasts.show(text),
            grid::GridAction::LoadFullValue(row, col) => app.request_full_value(tab_id, row, col),
            grid::GridAction::ShowValue => app.tabs[index].show_value_panel = true,
            grid::GridAction::Sort(sort) => app.change_table_view(index, |view| view.sort = sort),
            grid::GridAction::Filter(filter) => app.change_table_view(index, |view| {
                if !view.filters.contains(&filter) {
                    view.filters.push(filter);
                }
            }),
            grid::GridAction::Follow {
                schema,
                table,
                condition,
            } => app.open_table_where(tab_id, &schema, &table, condition),
            grid::GridAction::SaveCsv => {
                let missing = app.tabs[index].missing_from_result(result_index);

                if missing.is_empty() {
                    save_csv(app, tab_id, result_index);
                } else {
                    app.dialogs.push(Dialog::SaveIncomplete {
                        tab: tab_id,
                        result: result_index,
                        run: app.tabs[index].source.as_ref().map(|s| s.run_id),
                        missing,
                        loading: app.tabs[index].is_loading(),
                    });
                }
            }
            grid::GridAction::ExportCsv => export_all_rows(app, tab_id),
        }
    }
}

/// The filters of a table tab, each with a button that drops it. True when
/// one was dropped.
fn filter_bar(ui: &mut Ui, app: &mut App, index: usize) -> bool {
    let tab = &app.tabs[index];

    if tab.view.filters.is_empty() || !tab.view_unchanged() {
        return false;
    }

    let mut drop = None;
    ui.horizontal_wrapped(|ui| {
        ui.add_space(8.0);
        ui.label(RichText::new(icon::FUNNEL).color(app.palette.accent));

        for (position, filter) in tab.view.filters.iter().enumerate() {
            let text = RichText::new(format!("{filter}  {}", icon::X)).font(theme::mono());

            if ui.button(text).on_hover_text("Remove this filter").clicked() {
                drop = Some(position);
            }
        }
    });
    widgets::hairline(ui, &app.palette);

    if let Some(position) = drop {
        app.change_table_view(index, |view| {
            view.filters.remove(position);
        });
    }

    drop.is_some()
}

fn sql_dialog(title: &str) -> rfd::FileDialog {
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter("SQL", &["sql"])
        .add_filter("All files", &["*"])
}

fn open_files(app: &mut App) {
    for path in sql_dialog("Open SQL files").pick_files().unwrap_or_default() {
        app.open_file(&path);
    }
}

/// Asks for a name, then saves the tab there.
fn ask_and_save(app: &mut App, tab_id: u64) {
    let Some(index) = app.tab_index(tab_id) else {
        return;
    };
    let mut dialog = sql_dialog("Save the query");

    match &app.tabs[index].file {
        Some(file) => {
            dialog = dialog.set_file_name(file_name(&file.path));

            if let Some(folder) = file.path.parent() {
                dialog = dialog.set_directory(folder);
            }
        }
        None => dialog = dialog.set_file_name(format!("{}.sql", app.tabs[index].title)),
    }

    if let Some(path) = dialog.save_file() {
        app.save_tab_as(tab_id, &path);
    }
}

fn ask_for_csv(name: &str, title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter("CSV", &["csv"])
        .set_file_name(format!("{name}.csv"))
        .save_file()
}

/// Asks for a file, then reads the result again and saves all of its rows.
fn export_all_rows(app: &mut App, tab_id: u64) {
    let Some(name) = app.tab_index(tab_id).map(|index| app.tabs[index].title.clone()) else {
        return;
    };

    if let Some(path) = ask_for_csv(&name, "Save all rows (runs the query again)") {
        app.export_all_rows(tab_id, path);
    }
}

/// Asks for a file, then runs the current statement and saves its rows.
fn run_to_csv(app: &mut App) {
    let Some((sql, first_line)) = app.requested_sql(RunRequest::Current) else {
        return;
    };

    if let Some(text) = app.sql_export_blocked(&sql) {
        app.dialogs.push(Dialog::Notice {
            title: "This cannot run to a CSV file".into(),
            text,
        });
        return;
    }

    let name = app.active_tab().map(|tab| tab.title.clone()).unwrap_or_default();

    if let Some(path) = ask_for_csv(&name, "Run the query and save all rows") {
        app.run_to_file(sql, first_line, path);
    }
}

/// Asks where to save the rows that are loaded, and writes them as CSV.
fn save_csv(app: &mut App, tab: u64, result: usize) {
    let Some(tab) = app.tab_index(tab).map(|index| &app.tabs[index]) else {
        return;
    };
    let Some(result) = tab.results.get(result) else {
        return;
    };
    let Some(path) = ask_for_csv(&tab.title, "Save the loaded rows") else {
        return;
    };

    let text = export::to_csv_file(&grid::all_rows(&result.table));
    let rows = result.table.row_count();
    app.save_file(path, text, rows);
}

fn messages(ui: &mut Ui, palette: &Palette, messages: &[String]) {
    let spacing = ui.spacing().item_spacing.y;
    let line = ui.fonts_mut(|f| f.row_height(&theme::mono()));
    // Never less than a message takes, so that none is left out.
    let height = |message: &String| (message.split('\n').count() as f32 * line).ceil() + spacing;

    // A long script can have a message for each of its statements, so only those
    // in view are drawn.
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show_viewport(ui, |ui, view| {
            ui.spacing_mut().interact_size.y = line;
            let top = ui.min_rect().top();
            let mut y = 8.0;

            for (index, message) in messages.iter().enumerate() {
                let from = y;
                y += height(message);

                if y < view.top() || from > view.bottom() {
                    continue;
                }

                let area = egui::Rect::from_min_size(
                    egui::pos2(ui.max_rect().left(), top + from),
                    egui::vec2(ui.available_width(), y - from - spacing),
                );
                let place = egui::UiBuilder::new().id_salt(index).max_rect(area);
                ui.scope_builder(place.layout(egui::Layout::left_to_right(egui::Align::Min)), |ui| {
                    ui.add_space(12.0);
                    ui.add(
                        egui::Label::new(RichText::new(message).font(theme::mono()).color(palette.text))
                            .selectable(true),
                    );
                });
            }

            ui.expand_to_include_rect(egui::Rect::from_min_size(
                egui::pos2(ui.max_rect().left(), top),
                egui::vec2(1.0, y),
            ));
        });
}

fn value_panel(ui: &mut Ui, app: &mut App, index: usize) {
    let palette = app.palette;
    let tab_id = app.tabs[index].id;
    let mut load = None;

    egui::Panel::right(("value-panel", tab_id))
        .resizable(true)
        .default_size(340.0)
        .size_range(200.0..=900.0)
        .frame(
            egui::Frame::new()
                .fill(palette.panel)
                .inner_margin(egui::Margin::same(10))
                .stroke(Stroke::new(1.0, palette.border)),
        )
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let tab = &mut app.tabs[index];
            let Some(result) = tab.results.get(tab.active_result) else {
                return;
            };
            let Some((row, col)) = tab.grid.current() else {
                widgets::muted(ui, &palette, "Select a cell to see its full value.");
                return;
            };

            let Some(column) = result.table.columns.get(col) else {
                return;
            };

            let value = match (&tab.edit, tab.active_result) {
                (Some(edit), 0) => edit.value(&result.table, row, col),
                _ => result.table.get(row, col),
            };
            let full = tab
                .full_value
                .as_ref()
                .filter(|(r, c, _)| *r == row && *c == col)
                .map(|(_, _, text)| text.as_str());

            ui.horizontal(|ui| {
                ui.label(RichText::new(&column.name).font(theme::medium(13.0)));
                widgets::muted(ui, &palette, &column.type_name);
            });
            widgets::muted(ui, &palette, format!("Row {}", row + 1));
            ui.add_space(4.0);

            let Some(value) = full.or(value) else {
                ui.label(
                    RichText::new("NULL")
                        .font(theme::mono_italic())
                        .color(palette.text_faint),
                );
                return;
            };

            let cut = full.is_none() && is_cut(value);

            if tab.shown_value.0 != value {
                let pretty = export::pretty_json(value).unwrap_or_else(|| value.to_owned());
                tab.shown_value = (value.to_owned(), pretty);
            }

            let shown = tab.shown_value.1.as_str();

            ui.horizontal(|ui| {
                if ui.button(format!("{}  Copy", icon::COPY)).clicked() {
                    ui.ctx().copy_text(shown.to_owned());
                    app.toasts.show("Copied");
                }

                if cut {
                    if tab.edit.is_some() && tab.active_result == 0 {
                        if ui
                            .button(format!("{}  Load full value", icon::ARROWS_OUT_SIMPLE))
                            .clicked()
                        {
                            load = Some((row, col));
                        }
                    } else {
                        widgets::muted(ui, &palette, "Cut at 4 KB; open the table to load all of it.");
                    }
                }
            });
            ui.add_space(4.0);

            egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                ui.add(
                    egui::Label::new(RichText::new(shown).font(theme::mono()).color(palette.text))
                        .selectable(true)
                        .wrap(),
                );
            });
        });

    if let Some((row, col)) = load {
        app.request_full_value(tab_id, row, col);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_window::{CTRL, Window};

    #[test]
    fn only_the_messages_in_view_are_drawn() {
        let mut window = Window::new("SELECT 1");
        let mut list = vec!["one\ntwo\n\nfour".to_owned(), String::new(), "é after".into()];
        list.extend((0..20_000).map(|n| format!("message {n}")));
        window.app.active_tab_mut().unwrap().messages = list;
        window.rest();
        let shown = |window: &Window| {
            window
                .texts
                .iter()
                .filter(|(text, _)| text.starts_with("message "))
                .count()
        };
        assert!((3..100).contains(&shown(&window)), "{}", shown(&window));

        // In order, and none over another.
        let places = ["one\ntwo\n\nfour", "é after", "message 0", "message 1"].map(|text| window.place(text));
        assert!(
            places.windows(2).all(|pair| pair[0].bottom() <= pair[1].top() + 1.0),
            "{places:?}"
        );

        let area = window.place("message 1").center();
        window.wheel(area, -10_000_000.0);
        assert!(window.shows("message 19999") && !window.shows("message 0"));
        assert!((3..100).contains(&shown(&window)));
        window.wheel(area, 10_000_000.0);
        assert!(window.shows("message 0"));
    }

    #[test]
    fn the_active_tab_and_the_buttons_stay_in_sight() {
        let mut window = Window::new("SELECT 1");

        for _ in 0..14 {
            window.app.new_query_tab(String::new());
        }

        window.rest();
        let in_sight = |window: &Window, title: &str| {
            let (tab, plus) = (window.place(title), window.place(icon::PLUS));
            assert!(plus.right() < window.size.x, "{plus:?}");
            tab.left() > 0.0 && tab.right() < plus.left()
        };
        let last = window.app.active_tab().unwrap().title.clone();
        assert!(in_sight(&window, &last));

        // To a tab at the other end, and back with the keyboard.
        window.app.activate(0);
        window.rest();
        assert!(in_sight(&window, "users"));
        window.press(CTRL | egui::Modifiers::SHIFT, egui::Key::Tab);
        window.rest();
        assert_eq!(window.app.active_tab().unwrap().title, last);
        assert!(in_sight(&window, &last));

        // A longer name, and a smaller window.
        let long = "a much longer name for the same tab";
        let index = window.app.active;
        window.app.tabs[index].title = long.into();
        window.rest();
        assert!(in_sight(&window, long));
        window.app.tabs[index].title.clone_from(&last);
        window.size.x = 700.0;
        window.rest();
        assert!(in_sight(&window, &last));

        // The wheel moves the bar, and the bar stays there.
        window.wheel(window.place(&last).center(), 5000.0);
        assert!(in_sight(&window, "users") && window.app.active_tab().unwrap().title == last);
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(format_size(0), "0 bytes");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1024 * 1024 - 1), "1.0 MB");
        assert_eq!(format_size(96 * 1024 * 1024), "96.0 MB");
        assert_eq!(saved_text(1, 2048), "1 row (2.0 KB)");
    }

    #[test]
    fn formats_numbers_and_times() {
        assert_eq!(format_number(0), "0");
        assert_eq!(format_number(1000), "1,000");
        assert_eq!(format_number(1234567), "1,234,567");
        assert_eq!(format_elapsed(Duration::from_millis(420)), "420 ms");
        assert_eq!(format_elapsed(Duration::from_millis(1500)), "1.50 s");
        assert_eq!(format_elapsed(Duration::from_secs(75)), "1m 15s");
    }
}
