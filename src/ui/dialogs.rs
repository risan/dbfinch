//! Modal dialogs. Only one shows at a time: the last one pushed.

use std::sync::atomic::Ordering;

use egui::{RichText, Ui, Vec2};
use egui_phosphor::regular as icon;

use crate::config::ThemeChoice;
use crate::update::{self, State as UpdateState};
use crate::worker::TxAction;

use super::app::{APPLYING, Answered, App};
use super::connections::{self, ConnectionForm, FormResult};
use super::widgets;
use crate::theme;

pub enum Dialog {
    Connection(Box<ConnectionForm>),
    DeleteConnection {
        id: String,
        name: String,
    },
    /// Saving the connection form under this question loses changes to rows.
    SaveLosesEdits {
        id: String,
    },
    CloseTab {
        tab: u64,
    },
    DiscardEdits {
        tab: u64,
        count: usize,
    },
    /// Closing a tab that is saving rows to a file.
    StopExport {
        tab: u64,
    },
    /// Closing a tab with text that is not in its file.
    UnsavedFile {
        tab: u64,
    },
    /// Saving stopped: another program changed the file.
    FileChanged {
        tab: u64,
        /// The fingerprint it has now.
        disk: String,
    },
    RenameTab {
        tab: u64,
        title: String,
        focus: bool,
    },
    Quit,
    /// The window closes, but the text of these tabs could not be stored.
    TextNotStored {
        tabs: Vec<String>,
        error: String,
    },
    /// The window closes by itself once the files are written.
    FinishingSaves,
    /// Something the user must not miss.
    Notice {
        title: String,
        text: String,
    },
    ConfirmRun {
        tab: u64,
        sql: String,
        first_line: u32,
        dangers: Vec<String>,
        connection: String,
        prod: bool,
    },
    ApplyPreview {
        tab: u64,
        preview: String,
        /// What the preview shows, and so what is sent.
        statements: Vec<crate::db::ParamStatement>,
        count: usize,
        prod: bool,
    },
    SaveIncomplete {
        tab: u64,
        result: usize,
        /// The run that gave the result.
        run: Option<u64>,
        missing: Vec<String>,
        /// Whether rows were still arriving when `missing` was made.
        loading: bool,
    },
    GoToTable {
        query: String,
        selected: usize,
        focus: bool,
    },
    History {
        query: String,
        focus: bool,
    },
    Settings(SettingsPage),
    Update,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsPage {
    General,
    Shortcuts,
    About,
}

enum Outcome {
    Keep,
    Close,
}

const SHORTCUTS: &[(&str, &[(&str, &str)])] = &[
    (
        "RUN",
        &[
            ("Ctrl+Enter", "Run the selection, or the statement under the cursor"),
            ("Ctrl+Shift+Enter", "Run the whole tab"),
            ("Ctrl+L", "Show the estimated plan, without running"),
            ("Esc", "Cancel the running query, or close a popup or the find bar"),
        ],
    ),
    (
        "WRITE",
        &[
            ("Ctrl+Space", "Autocomplete"),
            ("Ctrl+/", "Comment or uncomment the lines"),
            ("Ctrl+F", "Find in the tab"),
            ("Ctrl+R", "Find and replace"),
            ("F3", "Next match (with Shift: previous)"),
            ("Ctrl+O", "Open .sql files"),
            ("Ctrl+S", "Save the tab to its file"),
            ("Ctrl+Shift+S", "Save the tab as another file"),
            ("Ctrl+H", "Query history"),
        ],
    ),
    (
        "MOVE AROUND",
        &[
            ("Ctrl+P", "Go to table"),
            ("Ctrl+T", "New query tab"),
            ("Ctrl+W", "Close tab"),
            ("Ctrl+Tab", "Next tab (with Shift: previous)"),
            ("F5", "Refresh the schema tree"),
            ("Ctrl+,", "Settings"),
            ("F1", "This list"),
        ],
    ),
    (
        "RESULTS",
        &[
            ("Ctrl+A", "Select all cells"),
            ("Ctrl+C", "Copy the selected cells"),
            ("Ctrl+Shift+C", "Copy them with column names"),
            ("F2 / Enter", "Edit the selected cell"),
            ("Ctrl+0", "Set the selected cell to NULL"),
        ],
    ),
];

pub fn show(ctx: &egui::Context, app: &mut App) {
    let Some(mut dialog) = app.dialogs.pop() else {
        return;
    };
    let below = app.dialogs.len();

    let modal = egui::Modal::new(egui::Id::unique("dialog")).frame(
        egui::Frame::popup(&ctx.global_style())
            .inner_margin(egui::Margin::same(20))
            .corner_radius(egui::CornerRadius::same(10)),
    );

    let response = modal.show(ctx, |ui| {
        ui.style_mut().spacing.item_spacing = Vec2::new(8.0, 8.0);
        body(ui, app, &mut dialog)
    });

    // Esc closes the top dialog unless a popup (a combo box) is open in it,
    // or it would throw away an edited connection form.
    let dirty_form = matches!(&dialog, Dialog::Connection(form) if form.is_dirty());
    let escape = response.is_top_modal
        && !response.any_popup_open
        && !dirty_form
        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let keep = matches!(response.inner, Outcome::Keep) && !escape;

    if !keep
        && let Dialog::Connection(form) = &dialog
        && let Some(id) = form.test_id
    {
        app.tests.remove(&id);
    }

    // Staying open after all: a later, ordinary quit must not start the app again.
    let stays_open = match dialog {
        Dialog::Quit => !app.allow_close,
        Dialog::FinishingSaves => !app.saves.is_empty(),
        Dialog::TextNotStored { .. } => !app.lose_text,
        _ => false,
    };

    if !keep && stays_open {
        app.updater.restart.store(false, Ordering::Relaxed);
        app.allow_close = false;
        app.lose_text = false;
    }

    if keep {
        // Dialogs pushed during this frame stack on top of this one, and those
        // that were under it stay there.
        let pushed = app.dialogs.split_off(below.min(app.dialogs.len()));
        app.dialogs.push(dialog);
        app.dialogs.extend(pushed);
    }
}

fn title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(theme::medium(16.0)));
    ui.add_space(4.0);
}

/// The confirm and cancel buttons of a question; `None` until one is clicked.
fn answer(ui: &mut Ui, palette: &theme::Palette, label: &str, danger: bool) -> Option<bool> {
    ui.add_space(8.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
        let confirm = if danger {
            widgets::danger_button(ui, palette, label)
        } else {
            widgets::primary_button(ui, palette, label)
        };
        let cancel = widgets::secondary_button(ui, "Cancel");

        if confirm.clicked() {
            Some(true)
        } else {
            cancel.clicked().then_some(false)
        }
    })
    .inner
}

enum Answer {
    First,
    Second,
    Cancel,
}

/// Like `answer`, for a question with two ways to go on. The first is the safe one.
fn three_answers(ui: &mut Ui, palette: &theme::Palette, first: &str, second: &str) -> Option<Answer> {
    ui.add_space(8.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
        let first = widgets::primary_button(ui, palette, first).clicked();
        let second = widgets::secondary_button(ui, second).clicked();
        let cancel = widgets::secondary_button(ui, "Cancel").clicked();

        if first {
            Some(Answer::First)
        } else if second {
            Some(Answer::Second)
        } else {
            cancel.then_some(Answer::Cancel)
        }
    })
    .inner
}

fn connection_saved(app: &mut App, id: &str) {
    if app.current.as_deref() == Some(id) || app.current.is_none() {
        app.select_connection(id);
    }
}

fn body(ui: &mut Ui, app: &mut App, dialog: &mut Dialog) -> Outcome {
    let palette = app.palette;

    match dialog {
        Dialog::Connection(form) => match connections::show_form(ui, app, form) {
            FormResult::Open => Outcome::Keep,
            FormResult::Cancel => Outcome::Close,
            FormResult::Saved(id) => {
                connection_saved(app, &id);
                Outcome::Close
            }
        },
        Dialog::SaveLosesEdits { id } => {
            ui.set_width(420.0);
            title(ui, "Discard your changes?");
            ui.label(format!("Edited but not applied: {}", app.tabs_with_edits(id)));
            ui.label("Saving these settings opens a new connection, and the changes are lost. To keep them, cancel and apply them first.");

            match answer(ui, &palette, "Discard and save", true) {
                Some(true) => {
                    // The form is right under this question.
                    if let Some(Dialog::Connection(mut form)) = app.dialogs.pop() {
                        if let FormResult::Saved(id) = connections::save(app, &mut form, true) {
                            if let Some(test) = form.test_id {
                                app.tests.remove(&test);
                            }

                            connection_saved(app, &id);
                        } else {
                            app.dialogs.push(Dialog::Connection(form));
                        }
                    }
                }
                Some(false) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::DeleteConnection { id, name } => {
            ui.set_width(420.0);
            title(ui, "Delete connection?");
            ui.label(format!(
                "\"{name}\" and its saved password will be removed. Its query history stays on disk."
            ));
            let edited = app.tabs_with_edits(id);

            if !edited.is_empty() {
                ui.label(format!("Edited but not applied, will be lost: {edited}"));
            }

            match answer(ui, &palette, "Delete", true) {
                Some(true) if app.is_applying_for(id) => {
                    app.toasts.show(APPLYING);
                    return Outcome::Keep;
                }
                Some(true) => connections::delete_connection(app, id),
                Some(false) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::DiscardEdits { tab, count } => {
            ui.set_width(420.0);
            title(ui, "Discard your changes?");
            ui.label(format!(
                "{count} changed row{} in this tab {} not applied yet.",
                if *count == 1 { "" } else { "s" },
                if *count == 1 { "is" } else { "are" }
            ));

            match answer(ui, &palette, "Discard and close", true) {
                Some(true) => {
                    if let Some(index) = app.tab_index(*tab) {
                        app.close_tab(index, Answered::Edits);
                    }
                }
                Some(false) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::StopExport { tab } => {
            let export = app.tab_index(*tab).and_then(|index| app.tabs[index].exporting());

            // It finished while the question was open.
            let Some(export) = export else {
                return Outcome::Close;
            };

            ui.set_width(420.0);
            title(ui, "Stop saving?");
            ui.label(format!(
                "This tab is still saving rows to {}. If you close it, the file is not saved.",
                export.file
            ));

            match answer(ui, &palette, "Stop and close", true) {
                Some(true) => app.stop_export_and_close(*tab),
                Some(false) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::RenameTab {
            tab,
            title: name,
            focus,
        } => {
            ui.set_width(360.0);
            title(ui, "Rename tab");
            let edit = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));

            if std::mem::take(focus) {
                edit.request_focus();
            }

            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

            match answer(ui, &palette, "Rename", false).or(enter.then_some(true)) {
                Some(true) if !name.trim().is_empty() => {
                    if let Some(index) = app.tab_index(*tab) {
                        app.tabs[index].title = name.trim().to_owned();
                        app.save_state();
                    }
                }
                Some(false) => {}
                _ => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::CloseTab { tab } => {
            ui.set_width(440.0);
            title(ui, "Uncommitted changes");
            ui.label("This tab has an open transaction. What should happen to its changes?");
            ui.add_space(8.0);
            let mut outcome = Outcome::Keep;
            let tab = *tab;
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let commit = widgets::primary_button(ui, &palette, "Commit and close").clicked();
                    let roll_back = widgets::secondary_button(ui, "Roll back and close").clicked();

                    if commit || roll_back {
                        if let Some(index) = app.tab_index(tab) {
                            app.tabs[index].close_after_transaction = true;
                        }

                        app.end_transaction(tab, if commit { TxAction::Commit } else { TxAction::Rollback });
                        outcome = Outcome::Close;
                    }

                    if widgets::secondary_button(ui, "Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            });
            outcome
        }
        Dialog::Update => update(ui, app),
        Dialog::Quit => {
            ui.set_width(440.0);
            title(ui, "Quit with unfinished work?");
            let titles = |lost: fn(&super::app::Tab) -> bool| {
                let titles: Vec<&str> = app.tabs.iter().filter(|t| lost(t)).map(|t| t.title.as_str()).collect();
                titles.join(", ")
            };
            let open = titles(|t| t.in_transaction);
            let pending = titles(|t| t.pending_edits() > 0);

            if !open.is_empty() {
                ui.label(format!("Not committed, will be rolled back: {open}"));
            }

            if !pending.is_empty() {
                ui.label(format!("Edited but not applied: {pending}"));
            }

            let files: Vec<&str> = app
                .tabs
                .iter()
                .filter_map(|t| Some(t.exporting()?.file.as_str()))
                .collect();

            if !files.is_empty() {
                ui.label(format!("Still being saved, will be stopped: {}", files.join(", ")));
            } else if open.is_empty() && pending.is_empty() {
                ui.label("Everything is finished now.");
            }

            match answer(ui, &palette, "Quit anyway", true) {
                Some(true) => {
                    app.allow_close = true;
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Some(false) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::FinishingSaves => {
            ui.set_width(440.0);
            title(ui, "Finishing a file");
            let files: Vec<&str> = app.saves.iter().map(|save| save.file.as_str()).collect();
            ui.label(format!(
                "Still saving {}. DBFinch closes when it is done.",
                files.join(", ")
            ));

            match answer(ui, &palette, "Close without it", true) {
                Some(true) => {
                    // Closing still asks about other unsaved work.
                    app.abandon_saves();
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Some(false) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::TextNotStored { tabs, error } => {
            ui.set_width(440.0);
            title(ui, "Your text could not be stored");
            ui.label(format!(
                "DBFinch keeps the text of your tabs for the next start, but it could not write it now. If you quit, \
                 the text of these tabs is lost: {}",
                tabs.join(", ")
            ));
            widgets::muted(ui, &palette, error.as_str());

            match answer(ui, &palette, "Quit and lose this text", true) {
                Some(true) => {
                    app.allow_close = true;
                    app.lose_text = true;
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Some(false) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::UnsavedFile { tab } => {
            let tab = *tab;
            let Some(index) = app.tab_index(tab) else {
                return Outcome::Close;
            };

            // A save that was running has ended while the question was open.
            if app.tabs[index].saving.is_none() {
                match &app.tabs[index].file {
                    Some(file) if file.unsaved => {}
                    Some(_) => {
                        app.close_tab(index, Answered::File);
                        return Outcome::Close;
                    }
                    // It failed, and the tab never had a file: the only copy is here.
                    None => return Outcome::Close,
                }
            }

            ui.set_width(440.0);
            title(ui, "Save your changes?");
            ui.label(format!(
                "The changes in {} are not in the file yet.",
                app.tabs[index].title
            ));

            match three_answers(ui, &palette, "Save", "Don't save") {
                Some(Answer::First) => app.save_and_close(tab),
                Some(Answer::Second) => app.close_tab(index, Answered::File),
                Some(Answer::Cancel) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::FileChanged { tab, disk } => {
            let Some(index) = app.tab_index(*tab) else {
                return Outcome::Close;
            };
            ui.set_width(440.0);
            title(ui, "The file has changed");
            ui.label(format!(
                "Another program changed {} since you opened or saved it here. If you overwrite it, those changes are \
                 lost.",
                app.tabs[index].title
            ));

            match three_answers(ui, &palette, "Save as…", "Overwrite") {
                Some(Answer::First) => super::ask_and_save(app, *tab),
                Some(Answer::Second) => app.overwrite_file(*tab, disk),
                Some(Answer::Cancel) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::Notice { title: heading, text } => {
            ui.set_width(440.0);
            title(ui, heading);
            ui.label(text.as_str());
            ui.add_space(8.0);
            let close = ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                widgets::primary_button(ui, &palette, "OK").clicked()
            });

            if close.inner { Outcome::Close } else { Outcome::Keep }
        }
        Dialog::ConfirmRun {
            tab,
            sql,
            first_line,
            dangers,
            connection,
            prod,
        } => {
            ui.set_width(560.0);

            if dangers.is_empty() {
                title(ui, &format!("{}  Write to {connection}?", icon::WARNING));
                ui.label("This connection is tagged Prod. Every write asks first.");
            } else {
                title(ui, &format!("{}  Run on {connection}?", icon::WARNING));

                for danger in dangers.iter() {
                    ui.label(
                        RichText::new(format!("•  {danger}")).color(palette.env_color(crate::config::EnvTag::Staging)),
                    );
                }
            }

            code_block(ui, app, sql, 220.0);

            match answer(ui, &palette, "Run", *prod || !dangers.is_empty()) {
                Some(true) => app.start_asked_run(*tab, sql.clone(), *first_line),
                Some(false) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::ApplyPreview {
            tab,
            preview,
            statements,
            count,
            prod,
        } => {
            ui.set_width(620.0);
            title(
                ui,
                &format!("Apply {count} change{}?", if *count == 1 { "" } else { "s" }),
            );
            widgets::muted(
                ui,
                &palette,
                "Runs in one transaction. If any statement fails, nothing is changed.",
            );
            code_block(ui, app, preview, 320.0);

            match answer(ui, &palette, "Apply", *prod) {
                Some(true) => app.apply_edits(*tab, std::mem::take(statements)),
                Some(false) => {}
                None => return Outcome::Keep,
            }

            Outcome::Close
        }
        Dialog::SaveIncomplete {
            tab,
            result,
            run,
            missing,
            loading,
        } => {
            let Some(shown) = app.tab_index(*tab).map(|index| &app.tabs[index]) else {
                return Outcome::Close;
            };

            // A new run dropped the rows this dialog is about.
            if shown.results.get(*result).is_none() || shown.source.as_ref().map(|s| s.run_id) != *run {
                return Outcome::Close;
            }

            // A run that starts or ends behind the dialog changes the reasons.
            if shown.is_loading() != *loading {
                *loading = shown.is_loading();
                *missing = shown.missing_from_result(*result);
            }

            ui.set_width(460.0);

            if missing.is_empty() {
                title(ui, "Save the file?");
                ui.label("The query finished. No rows or values are missing.");

                match answer(ui, &palette, "Save", false) {
                    Some(true) => super::save_csv(app, *tab, *result),
                    Some(false) => {}
                    None => return Outcome::Keep,
                }

                return Outcome::Close;
            }

            title(ui, "Save an incomplete file?");

            for reason in missing.iter() {
                ui.label(format!("•  {reason}"));
            }

            let blocked = app.tab_index(*tab).and_then(|index| app.export_blocked(index));

            if blocked.is_some() {
                match answer(ui, &palette, "Save anyway", false) {
                    Some(true) => super::save_csv(app, *tab, *result),
                    Some(false) => {}
                    None => return Outcome::Keep,
                }

                return Outcome::Close;
            }

            ui.label("Exporting all rows runs the query again and leaves nothing out.");
            ui.add_space(8.0);
            let mut outcome = Outcome::Close;
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                let all = widgets::primary_button(ui, &palette, "Export all rows…").clicked();
                let loaded = widgets::secondary_button(ui, "Save loaded rows…").clicked();
                let cancel = widgets::secondary_button(ui, "Cancel").clicked();

                if all {
                    super::export_all_rows(app, *tab);
                } else if loaded {
                    super::save_csv(app, *tab, *result);
                } else if !cancel {
                    outcome = Outcome::Keep;
                }
            });
            outcome
        }
        Dialog::GoToTable { query, selected, focus } => go_to_table(ui, app, query, selected, focus),
        Dialog::History { query, focus } => history(ui, app, query, focus),
        Dialog::Settings(page) => settings(ui, app, page),
    }
}

fn code_block(ui: &mut Ui, app: &App, text: &str, max_height: f32) {
    let palette = app.palette;
    egui::Frame::new()
        .fill(palette.surface)
        .stroke(egui::Stroke::new(1.0, palette.border))
        .corner_radius(egui::CornerRadius::same(theme::RADIUS))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::both().max_height(max_height).show(ui, |ui| {
                let job = super::editor::highlight(
                    text,
                    app.current_connection()
                        .map(|c| c.engine)
                        .unwrap_or(crate::config::Engine::Postgres),
                    &palette,
                );
                ui.add(egui::Label::new(job).selectable(true).extend());
            });
        });
}

fn go_to_table(ui: &mut Ui, app: &mut App, query: &mut String, selected: &mut usize, focus: &mut bool) -> Outcome {
    let palette = app.palette;
    ui.set_width(520.0);
    title(ui, "Go to table");

    let response = ui.add(
        egui::TextEdit::singleline(query)
            .hint_text("Type part of a table name")
            .desired_width(f32::INFINITY),
    );

    if *focus {
        response.request_focus();
        *focus = false;
    }

    if response.changed() {
        *selected = 0;
    }

    let Some(cache) = app.cache() else {
        widgets::muted(ui, &palette, "Choose a connection first.");
        return Outcome::Keep;
    };

    let lower = query.to_lowercase();
    let mut matches: Vec<(String, String, bool)> = Vec::new();
    let mut loading = false;

    for schema in &cache.schemas {
        match &schema.objects {
            Some(objects) => {
                for object in objects {
                    if crate::sqltext::contains_ignore_case(&object.name, &lower) {
                        matches.push((
                            schema.name.clone(),
                            object.name.clone(),
                            object.kind == crate::db::ObjectKind::View,
                        ));
                    }
                }
            }
            None => loading = true,
        }
    }

    matches.sort_by_cached_key(|(_, name, _)| {
        let l = name.to_lowercase();
        (!l.starts_with(&lower), l.len(), l)
    });
    matches.truncate(200);

    let (down, up, enter) = ui.input_mut(|i| {
        (
            i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
            i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
        )
    });

    if down {
        *selected = (*selected + 1).min(matches.len().saturating_sub(1));
    }

    if up {
        *selected = selected.saturating_sub(1);
    }

    let mut open = None;

    if enter && let Some(item) = matches.get(*selected) {
        open = Some((item.0.clone(), item.1.clone()));
    }

    egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
        for (index, (schema, table, view)) in matches.iter().enumerate() {
            let glyph = if *view { icon::EYE } else { icon::TABLE };
            let text = RichText::new(format!("{glyph}  {table}"));
            let row = ui.horizontal(|ui| {
                let response = ui.add(
                    egui::Button::selectable(index == *selected, text)
                        .min_size(Vec2::new(400.0, 24.0))
                        .right_text(""),
                );
                widgets::muted(ui, &palette, schema);
                response
            });

            if index == *selected && (down || up) {
                row.inner.scroll_to_me(None);
            }

            if row.inner.clicked() {
                open = Some((schema.clone(), table.clone()));
            }
        }

        if matches.is_empty() {
            widgets::muted(
                ui,
                &palette,
                if loading {
                    "Loading tables…"
                } else {
                    "No table matches."
                },
            );
        }
    });

    if let Some((schema, table)) = open {
        app.open_table(&schema, &table);
        return Outcome::Close;
    }

    Outcome::Keep
}

fn history(ui: &mut Ui, app: &mut App, query: &mut String, focus: &mut bool) -> Outcome {
    let palette = app.palette;
    ui.set_width(680.0);
    title(ui, "Query history");

    let Some(connection) = app.current_connection().cloned() else {
        widgets::muted(ui, &palette, "Choose a connection first.");
        return close_button(ui);
    };

    let response = ui.add(
        egui::TextEdit::singleline(query)
            .hint_text("Search")
            .desired_width(f32::INFINITY),
    );

    if *focus {
        response.request_focus();
        *focus = false;
    }

    let entries = app.history.search(&connection.id, query);
    let offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    let mut chosen = None;

    if entries.is_empty() {
        widgets::muted(ui, &palette, "Nothing yet. Queries you run show here.");
    }

    let row_height = 26.0;
    egui::ScrollArea::vertical()
        .max_height(420.0)
        .show_rows(ui, row_height, entries.len(), |ui, range| {
            for entry in &entries[range] {
                let when = time::OffsetDateTime::from_unix_timestamp(entry.at)
                    .ok()
                    .and_then(|t| {
                        t.to_offset(offset)
                            .format(time::macros::format_description!(
                                "[year]-[month]-[day] [hour]:[minute]"
                            ))
                            .ok()
                    })
                    .unwrap_or_default();
                let first: String = entry.sql.lines().next().unwrap_or("").chars().take(90).collect();
                let response = ui
                    .horizontal(|ui| {
                        ui.set_height(row_height - 4.0);
                        let status = if entry.ok {
                            RichText::new(icon::CHECK).color(palette.text_faint)
                        } else {
                            RichText::new(icon::X).color(palette.error)
                        };
                        ui.label(status);
                        let button = ui.add(
                            egui::Button::new(RichText::new(first).font(theme::mono()))
                                .frame(false)
                                .min_size(Vec2::new(430.0, 22.0))
                                .right_text(""),
                        );
                        widgets::muted(ui, &palette, format!("{when} · {} · {} ms", entry.database, entry.ms));
                        button
                    })
                    .inner
                    .on_hover_text(&entry.sql);

                if response.clicked() {
                    chosen = Some(entry.sql.clone());
                }
            }
        });

    ui.add_space(4.0);
    widgets::muted(ui, &palette, "Click a query to open it in a new tab.");

    if let Some(sql) = chosen {
        app.new_query_tab(sql);
        return Outcome::Close;
    }

    close_button(ui)
}

fn close_button(ui: &mut Ui) -> Outcome {
    let mut outcome = Outcome::Keep;
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if widgets::secondary_button(ui, "Close").clicked() {
                outcome = Outcome::Close;
            }
        });
    });
    outcome
}

fn settings(ui: &mut Ui, app: &mut App, page: &mut SettingsPage) -> Outcome {
    let palette = app.palette;
    ui.set_width(540.0);
    ui.horizontal(|ui| {
        for (choice, label) in [
            (SettingsPage::General, "General"),
            (SettingsPage::Shortcuts, "Shortcuts"),
            (SettingsPage::About, "About"),
        ] {
            let text = RichText::new(label).font(theme::medium(14.0));

            if ui.selectable_label(*page == choice, text).clicked() {
                *page = choice;
            }
        }
    });
    widgets::hairline(ui, &palette);
    ui.add_space(10.0);

    // Every page is as tall, so the tabs stay under the pointer. Small
    // windows and large scaling get a scroll bar.
    let height = (ui.ctx().content_rect().height() - 180.0).clamp(160.0, 380.0);
    egui::ScrollArea::vertical()
        .id_salt(*page as u8)
        .auto_shrink([false, false])
        .max_height(height)
        .show(ui, |ui| match page {
            SettingsPage::General => general_settings(ui, app),
            SettingsPage::Shortcuts => shortcut_list(ui, &palette),
            SettingsPage::About => about(ui, app),
        });

    close_button(ui)
}

/// One setting: its name, its control, and what it does in plain words.
fn setting(ui: &mut Ui, palette: &theme::Palette, name: &str, help: &str, control: impl FnOnce(&mut Ui)) {
    ui.spacing_mut().item_spacing.y = 2.0;
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(150.0, 24.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(150.0);
                ui.label(name);
            },
        );
        control(ui);
    });
    ui.horizontal(|ui| {
        ui.add_space(158.0);
        ui.set_height(16.0);
        ui.label(RichText::new(help).size(11.5).color(palette.text_faint));
    });
    ui.add_space(10.0);
}

fn update(ui: &mut Ui, app: &mut App) -> Outcome {
    let palette = app.palette;
    ui.set_width(420.0);

    let (confirm, cancel) = match &app.updater.state {
        UpdateState::Available(release) => {
            title(ui, &format!("DBFinch {} is available", release.version));
            ui.label(concat!(
                "You have ",
                env!("CARGO_PKG_VERSION"),
                ". Your connections, settings and tabs stay as they are."
            ));
            ui.hyperlink_to("What’s new", release.notes_url());
            ("Update and restart", "Not now")
        }
        UpdateState::Failed(_, error) => {
            title(ui, "The update did not work");
            ui.label(error);
            ui.label("DBFinch is unchanged. You can try again, or replace the file yourself.");
            ui.hyperlink_to("Open the download page", update::download_page());
            ("Try again", "Close")
        }
        UpdateState::Downloading(version) => {
            title(ui, &format!("Updating to {version}"));
            ui.visuals_mut().extreme_bg_color = palette.border;
            ui.add(
                egui::ProgressBar::new(f32::from(app.updater.percent()) / 100.0)
                    .desired_height(8.0)
                    .fill(palette.accent),
            );
            widgets::muted(ui, &palette, "You can hide this and keep working.");
            ("", "Hide")
        }
        UpdateState::Installed(version) => {
            title(ui, &format!("DBFinch {version} is ready"));
            ui.label("It starts the next time you open DBFinch, or now if you restart.");
            ("Restart now", "Later")
        }
        _ => return Outcome::Close,
    };

    ui.add_space(8.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
        let confirmed = !confirm.is_empty() && widgets::primary_button(ui, &palette, confirm).clicked();

        if widgets::secondary_button(ui, cancel).clicked() {
            return Outcome::Close;
        }

        if confirmed {
            match &app.updater.state {
                UpdateState::Installed(_) => {
                    app.restart(ui.ctx());
                    return Outcome::Close;
                }
                UpdateState::Available(release) | UpdateState::Failed(release, _) => {
                    let release = release.clone();
                    app.updater.install(release);
                }
                _ => {}
            }
        }

        Outcome::Keep
    })
    .inner
}

fn general_settings(ui: &mut Ui, app: &mut App) {
    let palette = app.palette;
    let before = app.settings.clone();
    let mut dragging = false;

    widgets::section_label(ui, &palette, "APPEARANCE");
    setting(ui, &palette, "Theme", "Colors of the whole window.", |ui| {
        for (choice, label) in [
            (ThemeChoice::System, "Follow Windows"),
            (ThemeChoice::Light, "Light"),
            (ThemeChoice::Dark, "Dark"),
        ] {
            ui.selectable_value(&mut app.settings.theme, choice, label);
        }
    });
    setting(
        ui,
        &palette,
        "Size",
        "Makes text and buttons smaller or larger.",
        |ui| {
            for scale in crate::config::TEXT_SCALES {
                ui.selectable_value(&mut app.settings.text_scale, scale, format!("{scale}%"));
            }
        },
    );

    ui.add_space(6.0);
    widgets::section_label(ui, &palette, "ROWS");
    let mut rows = |ui: &mut Ui, value: &mut usize, least: usize| {
        let drag = ui.add(
            egui::DragValue::new(value)
                .range(least..=crate::config::MAX_ROW_CAP)
                .speed(20.0)
                .suffix(" rows"),
        );
        dragging |= drag.dragged();
    };
    setting(
        ui,
        &palette,
        "Opening a table",
        "How many rows a table shows at first.",
        |ui| rows(ui, &mut app.settings.table_rows, 10),
    );
    setting(
        ui,
        &palette,
        "Running a query",
        "Reading stops at this many rows, or at 40 MB, to keep memory low.",
        |ui| rows(ui, &mut app.settings.row_cap, 100),
    );

    ui.add_space(6.0);
    widgets::section_label(ui, &palette, "UPDATES");
    setting(
        ui,
        &palette,
        "New versions",
        "Asks GitHub once a day. You decide when to install.",
        |ui| {
            ui.checkbox(&mut app.settings.check_updates, "Check automatically");

            match &app.updater.state {
                UpdateState::Checking => {
                    widgets::muted(ui, &palette, "Checking…");
                }
                UpdateState::UpToDate => {
                    widgets::muted(ui, &palette, "You have the latest version");
                }
                UpdateState::Idle | UpdateState::CheckFailed(_) => {
                    if ui.button("Check now").clicked() {
                        app.updater.check_now();
                    }
                }
                _ => {
                    if ui.button("Show the new version").clicked() {
                        app.dialogs.push(Dialog::Update);
                    }
                }
            }
        },
    );

    if let UpdateState::CheckFailed(error) = &app.updater.state {
        ui.label(RichText::new(error).color(palette.error));
    }

    if app.settings.theme != before.theme || app.settings.text_scale != before.text_scale {
        app.apply_theme_choice(ui.ctx());
    }

    // A drag changes the value on every frame; it is saved again on exit.
    if app.settings != before && !dragging {
        app.save_settings();
    }
}

fn shortcut_list(ui: &mut Ui, palette: &theme::Palette) {
    for (group, shortcuts) in SHORTCUTS {
        widgets::section_label(ui, palette, group);
        egui::Grid::new(group)
            .num_columns(2)
            .min_col_width(150.0)
            .spacing(Vec2::new(8.0, 6.0))
            .show(ui, |ui| {
                for (keys, what) in *shortcuts {
                    ui.label(RichText::new(*keys).font(theme::mono()));
                    ui.label(RichText::new(*what).color(palette.text_muted));
                    ui.end_row();
                }
            });
        ui.add_space(8.0);
    }
}

fn about(ui: &mut Ui, app: &mut App) {
    let palette = app.palette;
    ui.label(RichText::new(crate::config::APP_NAME).font(theme::medium(18.0)));
    widgets::muted(ui, &palette, concat!("Version ", env!("CARGO_PKG_VERSION")));
    ui.horizontal(|ui| {
        ui.hyperlink_to("Website", "https://dbfinch.risanb.com");
        ui.hyperlink_to("Source code", env!("CARGO_PKG_REPOSITORY"));
    });

    ui.add_space(10.0);
    widgets::section_label(ui, &palette, "YOUR DATA");
    ui.label("Passwords are kept in Windows Credential Manager. Everything else is in one folder:");
    ui.label(RichText::new(app.dirs.root.display().to_string()).font(theme::mono()));

    if ui.button(format!("{}  Open folder", icon::FOLDER_OPEN)).clicked()
        && let Err(error) = std::process::Command::new("explorer").arg(&app.dirs.root).spawn()
    {
        app.toasts.show(format!("Could not open the folder: {error}"));
    }
}
