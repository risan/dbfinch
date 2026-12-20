//! Modal dialogs. Only one shows at a time: the last one pushed.

use egui::{RichText, Ui, Vec2};
use egui_phosphor::regular as icon;

use crate::config::ThemeChoice;
use crate::worker::TxAction;

use super::app::App;
use super::connections::{self, ConnectionForm, FormResult};
use super::widgets;
use crate::theme;

pub enum Dialog {
    Connection(Box<ConnectionForm>),
    DeleteConnection {
        id: String,
        name: String,
    },
    CloseTab {
        tab: u64,
    },
    Quit,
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
        count: usize,
        prod: bool,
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
    Settings,
}

enum Outcome {
    Keep,
    Close,
}

pub const SHORTCUTS: &[(&str, &str)] = &[
    ("Ctrl+Enter", "Run the selection, or the statement under the cursor"),
    ("Ctrl+Shift+Enter", "Run the whole tab"),
    ("Esc", "Cancel the running query (or close a popup)"),
    ("Ctrl+T", "New query tab"),
    ("Ctrl+W", "Close tab"),
    ("Ctrl+Tab", "Next tab"),
    ("Ctrl+P", "Go to table"),
    ("Ctrl+H", "Query history"),
    ("Ctrl+Space", "Autocomplete"),
    ("Ctrl+C", "Copy selected cells as TSV"),
    ("Ctrl+A", "Select all cells (in the grid)"),
    ("F2 / Enter", "Edit the selected cell"),
    ("Ctrl+0", "Set the selected cell to NULL"),
    ("F5", "Refresh the schema tree"),
    ("Ctrl+,", "Settings"),
];

pub fn show(ctx: &egui::Context, app: &mut App) {
    let Some(mut dialog) = app.dialogs.pop() else {
        return;
    };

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

    if keep {
        // Dialogs pushed during this frame stack on top of this one.
        let pushed = std::mem::take(&mut app.dialogs);
        app.dialogs.push(dialog);
        app.dialogs.extend(pushed);
    }
}

fn title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(theme::medium(16.0)));
    ui.add_space(4.0);
}

fn body(ui: &mut Ui, app: &mut App, dialog: &mut Dialog) -> Outcome {
    let palette = app.palette;

    match dialog {
        Dialog::Connection(form) => match connections::show_form(ui, app, form) {
            FormResult::Open => Outcome::Keep,
            FormResult::Cancel => Outcome::Close,
            FormResult::Saved(id) => {
                if app.current.as_deref() == Some(id.as_str()) || app.current.is_none() {
                    app.select_connection(&id);
                }

                Outcome::Close
            }
        },
        Dialog::DeleteConnection { id, name } => {
            ui.set_width(420.0);
            title(ui, "Delete connection?");
            ui.label(format!(
                "\"{name}\" and its saved password will be removed. Its query history stays on disk."
            ));
            ui.add_space(8.0);
            let mut outcome = Outcome::Keep;
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::danger_button(ui, &palette, "Delete").clicked() {
                        connections::delete_connection(app, id);
                        outcome = Outcome::Close;
                    }

                    if widgets::secondary_button(ui, "Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            });
            outcome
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
                    if widgets::primary_button(ui, &palette, "Commit and close").clicked() {
                        if let Some(index) = app.tab_index(tab) {
                            app.tabs[index].close_after_transaction = true;
                        }

                        app.end_transaction(tab, TxAction::Commit);
                        outcome = Outcome::Close;
                    }

                    if widgets::secondary_button(ui, "Roll back and close").clicked() {
                        if let Some(index) = app.tab_index(tab) {
                            app.tabs[index].close_after_transaction = true;
                        }

                        app.end_transaction(tab, TxAction::Rollback);
                        outcome = Outcome::Close;
                    }

                    if widgets::secondary_button(ui, "Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            });
            outcome
        }
        Dialog::Quit => {
            ui.set_width(440.0);
            title(ui, "Quit with uncommitted changes?");
            let open: Vec<String> = app
                .tabs
                .iter()
                .filter(|t| t.in_transaction)
                .map(|t| t.title.clone())
                .collect();
            ui.label(format!(
                "These tabs have open transactions: {}. Quitting rolls them back.",
                open.join(", ")
            ));
            ui.add_space(8.0);
            let mut outcome = Outcome::Keep;
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::danger_button(ui, &palette, "Roll back and quit").clicked() {
                        app.allow_close = true;
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        outcome = Outcome::Close;
                    }

                    if widgets::secondary_button(ui, "Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            });
            outcome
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
            ui.add_space(8.0);
            let mut outcome = Outcome::Keep;
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let run = if *prod || !dangers.is_empty() {
                        widgets::danger_button(ui, &palette, "Run")
                    } else {
                        widgets::primary_button(ui, &palette, "Run")
                    };

                    if run.clicked() {
                        app.start_run(*tab, sql.clone(), *first_line);
                        outcome = Outcome::Close;
                    }

                    if widgets::secondary_button(ui, "Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            });
            outcome
        }
        Dialog::ApplyPreview {
            tab,
            preview,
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
            ui.add_space(8.0);
            let mut outcome = Outcome::Keep;
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let apply = if *prod {
                        widgets::danger_button(ui, &palette, "Apply")
                    } else {
                        widgets::primary_button(ui, &palette, "Apply")
                    };

                    if apply.clicked() {
                        app.apply_edits(*tab);
                        outcome = Outcome::Close;
                    }

                    if widgets::secondary_button(ui, "Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            });
            outcome
        }
        Dialog::GoToTable { query, selected, focus } => go_to_table(ui, app, query, selected, focus),
        Dialog::History { query, focus } => history(ui, app, query, focus),
        Dialog::Settings => settings(ui, app),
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
                    let name = object.name.to_lowercase();

                    if lower.is_empty() || name.contains(&lower) {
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

fn settings(ui: &mut Ui, app: &mut App) -> Outcome {
    let palette = app.palette;
    ui.set_width(520.0);
    title(ui, "Settings");

    egui::Grid::new("settings")
        .num_columns(2)
        .spacing(Vec2::new(16.0, 10.0))
        .show(ui, |ui| {
            ui.label(RichText::new("Theme").color(palette.text_muted));
            ui.horizontal(|ui| {
                let before = app.settings.theme;

                for (choice, label) in [
                    (ThemeChoice::System, "Follow Windows"),
                    (ThemeChoice::Light, "Light"),
                    (ThemeChoice::Dark, "Dark"),
                ] {
                    ui.selectable_value(&mut app.settings.theme, choice, label);
                }

                if app.settings.theme != before {
                    app.apply_theme_choice(ui.ctx());
                    app.save_settings();
                }
            });
            ui.end_row();

            ui.label(RichText::new("Row cap").color(palette.text_muted));
            ui.horizontal(|ui| {
                let response = ui.add(
                    egui::DragValue::new(&mut app.settings.row_cap)
                        .range(100..=50_000)
                        .speed(50.0)
                        .suffix(" rows"),
                );

                // Save once the drag ends, not on every step of it.
                if response.drag_stopped() || (response.changed() && !response.dragged()) {
                    app.save_settings();
                }

                widgets::muted(ui, &palette, "Reading stops here, or at 40 MB.");
            });
            ui.end_row();
        });

    ui.add_space(12.0);
    widgets::section_label(ui, &palette, "KEYBOARD SHORTCUTS");
    // Leave room for the rest of the dialog on small windows and large scaling.
    let max_height = (ui.ctx().content_rect().height() - 360.0).max(120.0);
    egui::ScrollArea::vertical().max_height(max_height).show(ui, |ui| {
        egui::Grid::new("shortcuts")
            .num_columns(2)
            .spacing(Vec2::new(16.0, 6.0))
            .striped(false)
            .show(ui, |ui| {
                for (keys, what) in SHORTCUTS {
                    ui.label(RichText::new(*keys).font(theme::mono()).color(palette.text));
                    ui.label(RichText::new(*what).color(palette.text_muted));
                    ui.end_row();
                }
            });
    });

    ui.add_space(8.0);
    widgets::muted(ui, &palette, format!("Files: {}", app.dirs.root.display()));
    close_button(ui)
}
