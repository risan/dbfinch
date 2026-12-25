//! The schema tree: schemas → tables and views → columns. Lazy per schema.

use egui::{RichText, Ui, Vec2};
use egui_phosphor::regular as icon;

use crate::config::Engine;
use crate::db::{ColumnInfo, ForeignKey, IndexInfo, ObjectKind, Routine, RoutineKind, ScriptOf, TableDetail};
use crate::sqltext::contains_ignore_case;
use crate::theme;

use super::app::{App, Detail, Group, Loaded, SchemaNode, SessionState};
use super::widgets;

enum TreeAction {
    ToggleSchema(String),
    LoadSchema(String),
    ToggleTable(String, String),
    LoadDetail(String, String),
    ToggleGroup(String, String, Group),
    LoadRoutines(String),
    ToggleRoutines(String, RoutineKind),
    /// `true` opens it in a tab, `false` copies it.
    Script(String, ScriptOf, bool),
    Open(String, String),
    SelectTop(String, String),
    Copy(String),
}

pub fn show(ui: &mut Ui, app: &mut App) {
    let palette = app.palette;

    if app.connections.is_empty() {
        widgets::empty_state(ui, &palette, icon::DATABASE, "Your tables show here.", None);
        return;
    }

    if app.meta.is_none() {
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            widgets::section_label(ui, &palette, "CONNECTIONS");
        });
        ui.add_space(4.0);
        connection_list(ui, app, f32::INFINITY);
        return;
    }

    let max_list_height = (ui.available_height() / 3.0).clamp(80.0, 220.0);
    let heading = RichText::new("CONNECTIONS")
        .font(theme::medium(11.5))
        .color(palette.text_muted);
    egui::CollapsingHeader::new(heading)
        .id_salt("sidebar-connections")
        .show_unindented(ui, |ui| connection_list(ui, app, max_list_height));
    widgets::hairline(ui, &palette);

    let Some(meta) = &app.meta else {
        return;
    };

    match &meta.state {
        SessionState::Opening { .. } | SessionState::Closed => {
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.add(egui::Spinner::new().size(14.0));
                widgets::muted(ui, &palette, "Connecting…");
            });
            return;
        }
        SessionState::Failed(error) => {
            let connection = app.connection(&meta.connection);
            ui.add_space(12.0);
            let (reconnect, copied_hint) = egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(8, 0))
                .show(ui, |ui| {
                    super::connections::connection_failure(ui, &palette, connection, error)
                })
                .inner;

            if copied_hint {
                app.toasts.show("Recovery hint copied");
            }

            if reconnect {
                app.reconnect_meta();
            }
            return;
        }
        SessionState::Ready => {}
    }

    // Filter and refresh.
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.add_space(8.0);
        ui.label(RichText::new(icon::MAGNIFYING_GLASS).color(palette.text_faint));
        let filter = ui.add(
            egui::TextEdit::singleline(&mut app.tree_filter)
                .hint_text("Filter")
                .frame(egui::Frame::NONE)
                .align(egui::Align2::LEFT_CENTER)
                .min_size(Vec2::new(0.0, 26.0))
                .desired_width(ui.available_width() - 40.0),
        );

        if filter.changed() && !app.tree_filter.is_empty() {
            app.load_visible_schemas();
        }

        if widgets::icon_button(ui, icon::ARROWS_CLOCKWISE, "Refresh (F5)").clicked() {
            app.refresh_tree();
        }
    });
    widgets::hairline(ui, &palette);

    let mut actions = Vec::new();

    let (Some(cache), Some(meta)) = (app.cache(), &app.meta) else {
        return;
    };
    // Views have neither indexes nor foreign keys in MySQL.
    let engine = app.current_connection().map(|c| c.engine);
    let views_have_detail = engine != Some(Engine::MySql);
    let filter = app.tree_filter.to_lowercase();
    let matching = !filter.is_empty();
    let matches_name = name_matcher(
        &filter,
        cache.schemas.iter().flat_map(|schema| {
            let objects = schema.objects.iter().flatten().map(|object| object.name.as_str());
            objects.chain(routines_of(schema).iter().map(|routine| routine.name.as_str()))
        }),
    );

    if let Some(error) = &cache.error {
        super::connections::error_box(ui, &palette, error);
    }

    let scroll = egui::ScrollArea::vertical()
        .id_salt("schema-tree")
        .auto_shrink([false, false]);
    scroll.show(ui, |ui| {
        ui.style_mut().spacing.item_spacing.y = 0.0;
        ui.add_space(4.0);

        if !cache.loaded {
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.add(egui::Spinner::new().size(12.0));
                widgets::muted(ui, &palette, "Loading schemas…");
            });
        }

        for schema in &cache.schemas {
            let objects = schema.objects.as_deref().unwrap_or(&[]);
            let mut visible = objects
                .iter()
                .filter(|object| matches_name(&object.name, &filter))
                .peekable();

            let showing_objects = schema.expanded || matching;

            // After the tables, which the user waits for.
            if showing_objects && schema.objects.is_some() && Loaded::is_missing(schema.routines.as_ref(), meta.session)
            {
                actions.push(TreeAction::LoadRoutines(schema.name.clone()));
            }

            let routines: Vec<&Routine> = routines_of(schema)
                .iter()
                .filter(|routine| matches_name(&routine.name, &filter))
                .collect();

            // While filtering, hide schemas with nothing that matches.
            if matching && schema.objects.is_some() && visible.peek().is_none() && routines.is_empty() {
                continue;
            }

            let caret = if showing_objects {
                icon::CARET_DOWN
            } else {
                icon::CARET_RIGHT
            };
            let count = schema.objects.as_ref().map(|o| o.len().to_string()).unwrap_or_default();
            let row = tree_row(ui, &palette, 0, caret, icon::FOLDER_SIMPLE, &schema.name, &count, false).response;

            if row.clicked() {
                actions.push(TreeAction::ToggleSchema(schema.name.clone()));
            }

            row.context_menu(|ui| {
                if ui.button(format!("{}  Copy name", icon::COPY)).clicked() {
                    actions.push(TreeAction::Copy(schema.name.clone()));
                    ui.close();
                }
            });

            if !showing_objects {
                continue;
            }

            if schema.loading && schema.objects.is_none() {
                ui.horizontal(|ui| {
                    ui.add_space(36.0);
                    ui.add(egui::Spinner::new().size(12.0));
                    widgets::muted(ui, &palette, "Loading…");
                });
            }

            if let Some(error) = &schema.error {
                ui.horizontal(|ui| {
                    ui.add_space(36.0);

                    if ui.link("Retry").on_hover_text(error).clicked() {
                        actions.push(TreeAction::LoadSchema(schema.name.clone()));
                    }

                    ui.label(RichText::new(error).color(palette.error));
                });
            }

            for object in visible {
                let glyph = match object.kind {
                    ObjectKind::Table => icon::TABLE,
                    ObjectKind::View => icon::EYE,
                };
                let expanded = schema.expanded_tables.contains(&object.name);
                let caret = if expanded { icon::CARET_DOWN } else { icon::CARET_RIGHT };
                let rows = object.row_estimate.map(format_count).unwrap_or_default();
                let row = tree_row(ui, &palette, 1, caret, glyph, &object.name, &rows, true);
                let caret_hit = row
                    .response
                    .interact_pointer_pos()
                    .is_some_and(|p| p.x < row.response.rect.left() + 8.0 + 16.0 + 18.0);

                if row.response.clicked() {
                    if caret_hit {
                        actions.push(TreeAction::ToggleTable(schema.name.clone(), object.name.clone()));
                    } else {
                        actions.push(TreeAction::Open(schema.name.clone(), object.name.clone()));
                    }
                }

                let kind = match object.kind {
                    ObjectKind::Table => "Table",
                    ObjectKind::View => "View",
                };
                let row = if row.cut {
                    row.response
                        .on_hover_text(format!("{kind} {}.{}", schema.name, object.name))
                } else {
                    row.response
                };
                let columns: &[ColumnInfo] = schema
                    .columns
                    .as_ref()
                    .and_then(|c| c.get(&object.name))
                    .map_or(&[], Vec::as_slice);

                row.context_menu(|ui| {
                    if ui.button(format!("{}  Open", icon::TABLE)).clicked() {
                        actions.push(TreeAction::Open(schema.name.clone(), object.name.clone()));
                        ui.close();
                    }

                    if ui.button(format!("{}  Select top 1000", icon::PLAY)).clicked() {
                        actions.push(TreeAction::SelectTop(schema.name.clone(), object.name.clone()));
                        ui.close();
                    }

                    ui.separator();

                    if ui.button(format!("{}  Copy name", icon::COPY)).clicked() {
                        actions.push(TreeAction::Copy(object.name.clone()));
                        ui.close();
                    }

                    if ui
                        .add_enabled(!columns.is_empty(), egui::Button::new("     Copy column list"))
                        .clicked()
                    {
                        let list = columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ");
                        actions.push(TreeAction::Copy(list));
                        ui.close();
                    }

                    let object = match object.kind {
                        ObjectKind::Table => ScriptOf::Table(object.name.clone()),
                        ObjectKind::View => ScriptOf::View(object.name.clone()),
                    };

                    if engine.is_some_and(|engine| object.is_available(engine)) {
                        script_items(ui, &schema.name, object, &mut actions);
                    }
                });

                if expanded {
                    if schema.columns.is_none() && schema.loading {
                        ui.horizontal(|ui| {
                            ui.add_space(56.0);
                            ui.add(egui::Spinner::new().size(12.0));
                        });
                    }

                    let detail = if object.kind == ObjectKind::Table || views_have_detail {
                        let key = (schema.name.clone(), object.name.clone());
                        let detail = cache.details.get(&key);

                        if Detail::is_missing(detail, meta.session) {
                            actions.push(TreeAction::LoadDetail(key.0, key.1));
                        }

                        detail
                    } else {
                        None
                    };
                    let foreign_keys = cache.foreign_keys_of(&schema.name, &object.name);

                    for column in columns {
                        let refers = foreign_keys.iter().any(|key| key.columns.contains(&column.name));
                        column_row(ui, &palette, column, refers);
                    }

                    match detail {
                        Some(Detail::Ready(detail)) => {
                            detail_rows(ui, &palette, schema, &object.name, detail, &mut actions);
                        }
                        Some(Detail::Loading(_)) => {
                            ui.horizontal(|ui| {
                                ui.add_space(LEAF_INDENT);
                                widgets::muted(ui, &palette, "Loading indexes and keys…");
                            });
                        }
                        Some(Detail::Failed(error)) => {
                            ui.horizontal(|ui| {
                                ui.add_space(LEAF_INDENT);

                                if ui.link("Retry").on_hover_text(error).clicked() {
                                    actions.push(TreeAction::LoadDetail(schema.name.clone(), object.name.clone()));
                                }

                                ui.add(egui::Label::new(RichText::new(error).color(palette.error)).wrap());
                            });
                        }
                        None => {}
                    }
                }
            }

            routine_rows(ui, &palette, schema, &routines, matching, &mut actions);
        }

        ui.add_space(8.0);
    });

    for action in actions {
        match action {
            TreeAction::ToggleSchema(name) => {
                let mut load = false;

                if let Some(node) = app.cache_mut().and_then(|c| c.schema_mut(&name)) {
                    node.expanded = !node.expanded;
                    load = node.expanded;
                }

                if load {
                    app.load_schema(&name);
                }
            }
            TreeAction::LoadSchema(name) => app.load_schema(&name),
            TreeAction::ToggleTable(schema, table) => {
                if let Some(node) = app.cache_mut().and_then(|c| c.schema_mut(&schema))
                    && !node.expanded_tables.remove(&table)
                {
                    node.expanded_tables.insert(table.clone());

                    // Drawing the table asks the first time. This asks again
                    // after an error.
                    if matches!(
                        app.cache()
                            .and_then(|c| c.details.get(&(schema.clone(), table.clone()))),
                        Some(Detail::Failed(_))
                    ) {
                        app.load_detail(&schema, &table);
                    }
                }
            }
            TreeAction::LoadDetail(schema, table) => app.load_detail(&schema, &table),
            TreeAction::ToggleGroup(schema, table, group) => {
                if let Some(node) = app.cache_mut().and_then(|c| c.schema_mut(&schema)) {
                    let key = (table, group);

                    if !node.open_groups.remove(&key) {
                        node.open_groups.insert(key);
                    }
                }
            }
            TreeAction::LoadRoutines(schema) => app.load_routines(&schema),
            TreeAction::ToggleRoutines(schema, kind) => {
                if let Some(node) = app.cache_mut().and_then(|c| c.schema_mut(&schema))
                    && !node.open_routines.remove(&kind)
                {
                    node.open_routines.insert(kind);
                }
            }
            TreeAction::Script(schema, object, open) => app.request_script(&schema, object, open),
            TreeAction::Open(schema, table) => app.open_table(&schema, &table),
            TreeAction::SelectTop(schema, table) => {
                let sql = app.select_sql(&schema, &table, 1000);
                app.new_query_tab(sql.clone());
                app.run_sql(sql, 1, false);
            }
            TreeAction::Copy(text) => {
                ui.ctx().copy_text(text);
                app.toasts.show("Copied");
            }
        }
    }
}

fn routines_of(schema: &SchemaNode) -> &[Routine] {
    match &schema.routines {
        Some(Loaded::Ready(routines)) => routines,
        _ => &[],
    }
}

/// The procedures and functions of a schema, each in a group that opens. A
/// filter opens both.
fn routine_rows(
    ui: &mut Ui,
    palette: &theme::Palette,
    schema: &SchemaNode,
    routines: &[&Routine],
    matching: bool,
    actions: &mut Vec<TreeAction>,
) {
    if let Some(Loaded::Failed(error)) = &schema.routines {
        ui.horizontal(|ui| {
            ui.add_space(36.0);

            if ui.link("Retry").on_hover_text(error).clicked() {
                actions.push(TreeAction::LoadRoutines(schema.name.clone()));
            }

            let text = format!("No procedures and functions: {error}");
            ui.add(egui::Label::new(RichText::new(text).color(palette.error)).wrap());
        });
    }

    for (kind, name) in [
        (RoutineKind::Procedure, "Procedures"),
        (RoutineKind::Function, "Functions"),
    ] {
        let group: Vec<&Routine> = routines.iter().copied().filter(|r| r.kind == kind).collect();

        if group.is_empty() {
            continue;
        }

        let open = matching || schema.open_routines.contains(&kind);
        let caret = if open { icon::CARET_DOWN } else { icon::CARET_RIGHT };
        let glyph = match kind {
            RoutineKind::Procedure => icon::GEAR_SIX,
            RoutineKind::Function => icon::FUNCTION,
        };
        let count = group.len().to_string();

        if tree_row(ui, palette, 1, caret, glyph, name, &count, true)
            .response
            .clicked()
        {
            actions.push(TreeAction::ToggleRoutines(schema.name.clone(), kind));
        }

        for routine in group.into_iter().filter(|_| open) {
            let arguments = format!("({})", routine.arguments);
            let glyph = (icon::DOT_OUTLINE, palette.text_faint);
            let row = leaf_row(ui, palette, 2, glyph, &routine.name, &arguments, true);
            let row = row.on_hover_ui(|ui| {
                ui.label(format!("{}{arguments}", routine.name));
            });
            let script = || ScriptOf::Routine(routine.clone());

            if row.clicked() {
                actions.push(TreeAction::Script(schema.name.clone(), script(), true));
            }

            row.context_menu(|ui| {
                if ui.button(format!("{}  Copy name", icon::COPY)).clicked() {
                    actions.push(TreeAction::Copy(routine.name.clone()));
                    ui.close();
                }

                script_items(ui, &schema.name, script(), actions);
            });
        }
    }
}

fn script_items(ui: &mut Ui, schema: &str, object: ScriptOf, actions: &mut Vec<TreeAction>) {
    for (label, open) in [("     Copy CREATE script", false), ("     Open CREATE script", true)] {
        if ui.button(label).clicked() {
            actions.push(TreeAction::Script(schema.to_owned(), object.clone(), open));
            ui.close();
        }
    }
}

/// The indexes and foreign keys under a table, each in a group that opens.
fn detail_rows(
    ui: &mut Ui,
    palette: &theme::Palette,
    schema: &SchemaNode,
    table: &str,
    detail: &TableDetail,
    actions: &mut Vec<TreeAction>,
) {
    let mut group = |ui: &mut Ui, group: Group, glyph: &str, name: &str, count: usize| {
        if count == 0 {
            return false;
        }

        let open = schema.open_groups.contains(&(table.to_owned(), group));
        let caret = if open { icon::CARET_DOWN } else { icon::CARET_RIGHT };
        let row = tree_row(ui, palette, 2, caret, glyph, name, &count.to_string(), true);

        if row.response.clicked() {
            actions.push(TreeAction::ToggleGroup(schema.name.clone(), table.to_owned(), group));
        }

        open
    };
    let indexes = group(ui, Group::Indexes, icon::LIGHTNING, "Indexes", detail.indexes.len());
    let mut copied = None;

    for index in detail.indexes.iter().filter(|_| indexes) {
        let row = leaf_row(
            ui,
            palette,
            3,
            (icon::DOT_OUTLINE, palette.text_faint),
            &index.name,
            &index_text(index),
            true,
        )
        .on_hover_text(index_hint(index));
        copied = copy_name(&row, &index.name).or(copied);
    }

    let keys = group(
        ui,
        Group::ForeignKeys,
        icon::LINK_SIMPLE,
        "Foreign keys",
        detail.foreign_keys.len(),
    );

    for key in detail.foreign_keys.iter().filter(|_| keys) {
        let text = foreign_key_text(key, &schema.name);
        let row = leaf_row(
            ui,
            palette,
            3,
            (icon::ARROW_RIGHT, palette.text_faint),
            &key.name,
            &text,
            true,
        )
        .on_hover_text(foreign_key_hint(key, &text));

        if row.clicked() {
            actions.push(TreeAction::Open(key.ref_schema.clone(), key.ref_table.clone()));
        }

        copied = copy_name(&row, &key.name).or(copied);
    }

    actions.extend(copied.map(TreeAction::Copy));
}

/// The menu of a row that has only a name to copy.
fn copy_name(row: &egui::Response, name: &str) -> Option<String> {
    let mut copied = None;
    row.context_menu(|ui| {
        if ui.button(format!("{}  Copy name", icon::COPY)).clicked() {
            copied = Some(name.to_owned());
            ui.close();
        }
    });
    copied
}

/// `(a, b DESC) unique`
fn index_text(index: &IndexInfo) -> String {
    let mut text = format!("({})", index.columns.join(", "));

    if index.primary_key {
        text.push_str(" primary key");
    } else if index.unique {
        text.push_str(" unique");
    }

    for word in index.method.as_deref().into_iter().chain(index.unused) {
        text.push(' ');
        text.push_str(word);
    }

    text
}

fn index_hint(index: &IndexInfo) -> String {
    let mut hint = format!("{}\n{}", index.name, index_text(index));

    if !index.included.is_empty() {
        hint.push_str(&format!("\nincludes {}", index.included.join(", ")));
    }

    if let Some(filter) = &index.filter {
        hint.push_str(&format!("\nonly rows where {filter}"));
    }

    hint
}

/// `customer_id → customers.id`, with the schema when it is another one.
fn foreign_key_text(key: &ForeignKey, schema: &str) -> String {
    let list = |columns: &[String]| match columns {
        [one] => one.clone(),
        many => format!("({})", many.join(", ")),
    };
    let target = if key.ref_schema == schema {
        key.ref_table.clone()
    } else {
        format!("{}.{}", key.ref_schema, key.ref_table)
    };
    let dot = if key.ref_columns.len() == 1 { "." } else { " " };
    format!("{} → {target}{dot}{}", list(&key.columns), list(&key.ref_columns))
}

fn foreign_key_hint(key: &ForeignKey, text: &str) -> String {
    let mut hint = format!("{}\n{text}", key.name);

    for (change, rule) in [("delete", &key.on_delete), ("update", &key.on_update)] {
        if let Some(rule) = rule {
            hint.push_str(&format!("\non {change} {rule}"));
        }
    }

    hint
}

struct Row {
    response: egui::Response,
    /// The name did not fit.
    cut: bool,
}

#[allow(clippy::too_many_arguments)]
fn tree_row(
    ui: &mut Ui,
    palette: &theme::Palette,
    depth: usize,
    caret: &str,
    glyph: &str,
    name: &str,
    trailing: &str,
    small_caret: bool,
) -> Row {
    let height = theme::ROW_HEIGHT;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), egui::Sense::click());

    // Long trees: lay out and paint only the rows on screen.
    if !ui.is_rect_visible(rect) {
        return Row { response, cut: false };
    }

    if response.hovered() {
        ui.painter()
            .rect_filled(rect.shrink2(Vec2::new(4.0, 0.0)), theme::RADIUS as f32, palette.hover);
    }

    let painter = ui.painter_at(rect);
    let mut x = rect.left() + 8.0 + depth as f32 * 16.0;
    let y = rect.center().y;
    let caret_size = if small_caret { 10.0 } else { 11.0 };
    painter.text(
        egui::pos2(x + 6.0, y),
        egui::Align2::CENTER_CENTER,
        caret,
        egui::FontId::proportional(caret_size),
        palette.text_faint,
    );
    x += 18.0;
    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        glyph,
        egui::FontId::proportional(14.0),
        palette.text_muted,
    );
    x += 20.0;

    let trailing_width = if trailing.is_empty() {
        0.0
    } else {
        let galley = painter.layout_no_wrap(
            trailing.to_owned(),
            egui::FontId::proportional(11.5),
            palette.text_faint,
        );
        let width = galley.size().x;
        painter.galley(
            egui::pos2(rect.right() - 12.0 - width, y - galley.size().y / 2.0),
            galley,
            palette.text_faint,
        );
        width + 16.0
    };

    let name_rect = egui::Rect::from_min_max(
        egui::pos2(x, rect.top()),
        egui::pos2(rect.right() - 12.0 - trailing_width, rect.bottom()),
    );
    let galley = painter.layout_no_wrap(
        name.to_owned(),
        egui::FontId::proportional(theme::UI_SIZE),
        palette.text,
    );
    let cut = galley.size().x > name_rect.width();
    painter
        .with_clip_rect(name_rect)
        .galley(egui::pos2(x, y - galley.size().y / 2.0), galley, palette.text);

    Row { response, cut }
}

/// Keep substring results when any match the lowercase filter.
fn name_matcher<'a>(needle: &str, mut names: impl Iterator<Item = &'a str>) -> fn(&str, &str) -> bool {
    if needle.is_empty() || names.any(|name| contains_ignore_case(name, needle)) {
        contains_ignore_case
    } else {
        contains_subsequence
    }
}

/// The needle is already lowercase.
fn contains_subsequence(haystack: &str, needle: &str) -> bool {
    if haystack.is_ascii() && needle.is_ascii() {
        let mut bytes = haystack.bytes();
        return needle
            .bytes()
            .all(|byte| bytes.by_ref().any(|candidate| candidate.eq_ignore_ascii_case(&byte)));
    }

    let lowercase = haystack.to_lowercase();
    let mut chars = lowercase.chars();
    needle.chars().all(|ch| chars.by_ref().any(|candidate| candidate == ch))
}

fn connection_list(ui: &mut Ui, app: &mut App, max_height: f32) {
    let palette = app.palette;
    let mut chosen = None;

    let scroll = egui::ScrollArea::vertical()
        .id_salt("sidebar-connection-list")
        .max_height(max_height)
        .auto_shrink([false, true]);
    scroll.show(ui, |ui| {
        ui.style_mut().spacing.item_spacing.y = 0.0;

        for connection in &app.connections {
            let active = app.current.as_deref() == Some(connection.id.as_str());
            let (rect, response) = ui.allocate_exact_size(
                Vec2::new(ui.available_width(), theme::ROW_HEIGHT + 4.0),
                if connection.enabled {
                    egui::Sense::click()
                } else {
                    egui::Sense::hover()
                },
            );

            if !ui.is_rect_visible(rect) {
                continue;
            }

            if active || (response.hovered() && connection.enabled) {
                let background = if active { palette.accent_soft } else { palette.hover };
                ui.painter()
                    .rect_filled(rect.shrink2(Vec2::new(4.0, 0.0)), theme::RADIUS as f32, background);
            }

            let painter = ui.painter_at(rect);
            let y = rect.center().y;
            painter.circle_filled(
                egui::pos2(rect.left() + 18.0, y),
                4.0,
                super::connections::connection_color(&palette, connection),
            );
            let color = if connection.enabled {
                palette.text
            } else {
                palette.text_faint
            };
            let engine = painter.text(
                egui::pos2(rect.right() - 12.0, y),
                egui::Align2::RIGHT_CENTER,
                connection.engine.label(),
                egui::FontId::proportional(11.5),
                palette.text_faint,
            );
            let name_rect = egui::Rect::from_x_y_ranges(rect.left() + 32.0..=engine.left() - 8.0, rect.y_range());
            painter.with_clip_rect(name_rect).text(
                egui::pos2(name_rect.left(), y),
                egui::Align2::LEFT_CENTER,
                &connection.name,
                egui::FontId::proportional(theme::UI_SIZE),
                color,
            );

            if !connection.enabled {
                response.on_hover_text("Disabled");
            } else if response.clicked() && !active {
                chosen = Some(connection.id.clone());
            }
        }

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);

            if ui.button(format!("{}  Add connection", icon::PLUS)).clicked() {
                app.add_connection();
            }
        });
    });

    if let Some(id) = chosen {
        app.select_connection(&id);
    }
}

fn column_row(ui: &mut Ui, palette: &theme::Palette, column: &ColumnInfo, refers: bool) {
    let glyph = if column.primary_key {
        (icon::KEY, palette.env_color(crate::config::EnvTag::Staging))
    } else if refers {
        (icon::LINK_SIMPLE, palette.text_faint)
    } else {
        (icon::DOT_OUTLINE, palette.text_faint)
    };
    let null = if column.nullable { "" } else { " not null" };
    let kind = format!("{}{null}", column.type_name);
    leaf_row(ui, palette, 2, glyph, &column.name, &kind, false);
}

/// Where the glyph of a row under a table starts.
const LEAF_INDENT: f32 = 8.0 + 2.0 * 16.0 + 18.0;

/// A row without a caret: a name, and what is known about it in a faint color.
fn leaf_row(
    ui: &mut Ui,
    palette: &theme::Palette,
    depth: usize,
    (glyph, color): (&str, egui::Color32),
    name: &str,
    about: &str,
    clickable: bool,
) -> egui::Response {
    let sense = if clickable {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), theme::ROW_HEIGHT - 2.0), sense);

    if !ui.is_rect_visible(rect) {
        return response;
    }

    if clickable && response.hovered() {
        ui.painter()
            .rect_filled(rect.shrink2(Vec2::new(4.0, 0.0)), theme::RADIUS as f32, palette.hover);
    }

    let painter = ui.painter_at(rect);
    let y = rect.center().y;
    let x = rect.left() + LEAF_INDENT + (depth as f32 - 2.0) * 16.0;
    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        glyph,
        egui::FontId::proportional(12.0),
        color,
    );

    let name = painter.layout_no_wrap(name.to_owned(), egui::FontId::proportional(12.5), palette.text);
    let name_width = name.size().x;
    painter.galley(egui::pos2(x + 18.0, y - name.size().y / 2.0), name, palette.text);

    painter.text(
        egui::pos2(x + 18.0 + name_width + 8.0, y),
        egui::Align2::LEFT_CENTER,
        about,
        egui::FontId::proportional(11.5),
        palette.text_faint,
    );
    response
}

pub fn format_count(count: i64) -> String {
    if count < 0 {
        return String::new();
    }

    match count {
        0..=999 => count.to_string(),
        1_000..=999_999 => format!("{:.1}k", count as f64 / 1_000.0).replace(".0k", "k"),
        _ => format!("{:.1}M", count as f64 / 1_000_000.0).replace(".0M", "M"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{DbError, DbObject};
    use crate::ui::app::TabKind;
    use crate::ui::test_window::Window;
    use crate::worker::{Command, Event, SessionId};

    /// A window with a tree of `orders`, `users` and the view `totals`.
    fn window() -> Window {
        let mut window = Window::new("SELECT 1");
        let object = |name: &str, kind| DbObject {
            name: name.into(),
            kind,
            row_estimate: Some(12_345),
        };
        let column = |name: &str, primary_key| ColumnInfo {
            table: "orders".into(),
            name: name.into(),
            type_name: "int".into(),
            nullable: false,
            primary_key,
        };
        let node = window.app.cache_mut().unwrap().schema_mut("public").unwrap();
        node.expanded = true;
        node.objects = Some(vec![
            object("orders", ObjectKind::Table),
            object("users", ObjectKind::Table),
            object("totals", ObjectKind::View),
        ]);
        let columns = vec![column("id", true), column("user_id", false), column("note", false)];
        node.columns.as_mut().unwrap().insert("orders".into(), columns);
        window.tree = Some(300.0);
        window.wait();
        asked(&mut window);
        window
    }

    /// The tables whose details were asked for since the last call.
    fn asked(window: &mut Window) -> Vec<(SessionId, String)> {
        let mut tables = Vec::new();

        while let Ok(command) = window.commands.try_recv() {
            if let Command::LoadDetail { session, schema, table } = command {
                assert_eq!(schema, "public");
                tables.push((session, table));
            }
        }

        tables
    }

    fn toggle(window: &mut Window, table: &str) {
        let place = window.place(table);
        // The caret is before the icon.
        window.click_at(egui::pos2(place.left() - 32.0, place.center().y));
    }

    fn answer(window: &mut Window, session: SessionId, table: &str, result: Result<TableDetail, &str>) {
        window.app.handle_event(Event::Detail {
            session,
            schema: "public".into(),
            table: table.into(),
            result: result.map_err(DbError::new),
        });
        window.wait();
    }

    fn detail() -> TableDetail {
        TableDetail {
            indexes: vec![
                IndexInfo {
                    name: "orders_pk".into(),
                    columns: vec!["id".into()],
                    unique: true,
                    primary_key: true,
                    ..Default::default()
                },
                IndexInfo {
                    name: "orders_words".into(),
                    columns: vec!["note".into(), "id DESC".into()],
                    included: vec!["user_id".into()],
                    method: Some("gin".into()),
                    filter: Some("(id > 3)".into()),
                    unused: Some("invalid"),
                    ..Default::default()
                },
            ],
            foreign_keys: vec![ForeignKey {
                name: "orders_user".into(),
                columns: vec!["user_id".into()],
                ref_schema: "public".into(),
                ref_table: "users".into(),
                ref_columns: vec!["id".into()],
                on_delete: Some("cascade".into()),
                ..Default::default()
            }],
        }
    }

    fn routine(name: &str, arguments: &str, kind: RoutineKind) -> Routine {
        Routine {
            name: name.into(),
            arguments: arguments.into(),
            kind,
            id: Some(7),
        }
    }

    fn answer_routines(window: &mut Window, session: SessionId, result: Result<Vec<Routine>, &str>) {
        window.app.handle_event(Event::Routines {
            session,
            schema: "public".into(),
            result: result.map_err(DbError::new),
        });
        window.wait();
    }

    /// A window whose tree has one procedure and two functions of one name.
    fn window_with_routines() -> Window {
        let mut window = window();
        let session = session(&window);
        let routines = vec![
            routine("add_order", "IN a integer", RoutineKind::Procedure),
            routine("total", "a integer", RoutineKind::Function),
            routine("total", "a text, b text", RoutineKind::Function),
        ];
        answer_routines(&mut window, session, Ok(routines));
        window
    }

    /// Everything sent since the last call, but not the details of a table.
    fn sent(window: &mut Window) -> Vec<Command> {
        let mut commands = Vec::new();

        while let Ok(command) = window.commands.try_recv() {
            commands.push(command);
        }

        commands
    }

    /// The scripts asked for since the last call. Nothing may run by itself.
    fn scripts(window: &mut Window) -> Vec<(u64, ScriptOf)> {
        let mut scripts = Vec::new();

        for command in sent(window) {
            assert!(!matches!(command, Command::Execute { .. }));

            if let Command::LoadScript { request_id, object, .. } = command {
                scripts.push((request_id, object));
            }
        }

        scripts
    }

    fn answer_script(window: &mut Window, request_id: u64, result: Result<&str, &str>) {
        window.app.handle_event(Event::Script {
            request_id,
            result: result.map(str::to_owned).map_err(DbError::new),
        });
    }

    #[test]
    fn a_schema_shows_its_procedures_and_functions() {
        let mut window = window_with_routines();
        assert!(window.shows("Procedures") && window.shows("Functions"));
        assert!(!window.shows("add_order"), "closed at first");
        window.click_at(window.place("Functions").center());
        assert!(window.shows("(a integer)") && window.shows("(a text, b text)"));
        assert!(!window.shows("add_order"));

        // Both stay as they are when the tree is read again.
        let objects = window
            .app
            .cache_mut()
            .unwrap()
            .schema_mut("public")
            .unwrap()
            .objects
            .take();
        sent(&mut window);
        window.app.refresh_tree();
        window.wait();
        let asks = |commands: &[Command]| {
            commands
                .iter()
                .filter(|c| matches!(c, Command::LoadRoutines { .. }))
                .count()
        };
        assert_eq!(asks(&sent(&mut window)), 0, "the tables come first");
        let session = session(&window);
        window.app.handle_event(Event::Objects {
            session,
            schema: "public".into(),
            result: Ok(objects.unwrap()),
        });
        window.wait();
        assert_eq!(asks(&sent(&mut window)), 1);
        let again = vec![routine("total", "a integer", RoutineKind::Function)];
        answer_routines(&mut window, session, Ok(again));
        assert!(window.shows("(a integer)"));
        assert!(!window.shows("Procedures"), "an empty group is not shown");
    }

    #[test]
    fn an_error_in_the_routines_leaves_the_tables() {
        let mut window = window();
        let session = session(&window);
        answer_routines(&mut window, session, Err("denied"));
        assert!(window.shows("orders") && window.shows("No procedures and functions: denied"));
        sent(&mut window);
        window.wait();
        assert!(sent(&mut window).is_empty(), "not again by itself");
        window.click_at(window.place("Retry").center());
        assert!(matches!(sent(&mut window)[..], [Command::LoadRoutines { .. }]));

        // The session closes before it answers.
        let new = window.app.next_id();
        window.app.meta.as_mut().unwrap().session = new;
        window.wait();
        assert!(matches!(sent(&mut window)[..], [Command::LoadRoutines { session, .. }] if session == new));
        answer_routines(&mut window, new, Ok(vec![routine("p", "", RoutineKind::Procedure)]));
        assert!(window.shows("Procedures"));
    }

    #[test]
    fn the_filter_finds_routines() {
        let mut window = window_with_routines();
        window.app.tree_filter = "add".into();
        window.wait();
        assert!(window.shows("add_order") && window.shows("Procedures"));
        assert!(!window.shows("Functions") && !window.shows("orders") && !window.shows("total"));
        window.app.tree_filter = "nothing like it".into();
        window.wait();
        assert!(!window.shows("public"));
    }

    #[test]
    fn a_click_on_a_routine_opens_its_script() {
        let mut window = window_with_routines();
        window.click_at(window.place("Functions").center());
        window.click_at(window.place("(a text, b text)").center());
        window.click_at(window.place("(a text, b text)").center());
        let asked = scripts(&mut window);
        let wanted = routine("total", "a text, b text", RoutineKind::Function);
        assert_eq!(asked.len(), 1, "a second click does not ask again");
        assert_eq!(asked[0].1, ScriptOf::Routine(wanted));

        // The user goes on to another connection meanwhile.
        let own = window.app.current.clone().unwrap();
        let other = crate::config::Connection {
            name: "Other".into(),
            ..Default::default()
        };
        window.app.connections.push(other.clone());
        window.app.select_connection(&other.id);
        answer_script(&mut window, asked[0].0, Ok("CREATE FUNCTION total"));
        window.wait();
        let tab = window.app.active_tab().unwrap();
        assert_eq!((tab.title.as_str(), &tab.kind), ("total", &TabKind::Query));
        assert_eq!((&tab.connection, tab.database.as_str()), (&own, "db"));
        assert_eq!(tab.editor.text, "CREATE FUNCTION total");
        assert!(!tab.is_running());
        assert!(scripts(&mut window).is_empty());
    }

    #[test]
    fn scripts_are_copied_from_the_menu_in_any_order() {
        let mut window = window();

        for (object, engine, items) in [
            ("totals", Engine::Postgres, 2),
            ("orders", Engine::MySql, 2),
            ("users", Engine::SqlServer, 0),
        ] {
            window.app.connections[0].engine = engine;
            window.menu_at(window.place(object).center());
            let shown = window
                .texts
                .iter()
                .filter(|(t, _)| t.ends_with("CREATE script"))
                .count();
            assert_eq!(shown, items, "{object}");

            if items > 0 {
                window.click_at(window.place("Copy CREATE script").center());
            } else {
                window.press(crate::ui::test_window::NONE, egui::Key::Escape);
            }
        }

        let asked = scripts(&mut window);
        assert_eq!(asked[0].1, ScriptOf::View("totals".into()));
        assert_eq!(asked[1].1, ScriptOf::Table("orders".into()));
        let tabs = window.app.tabs.len();

        answer_script(&mut window, asked[1].0, Ok("CREATE TABLE orders"));
        assert_eq!(window.app.to_copy.as_deref(), Some("CREATE TABLE orders"));
        assert_eq!(window.app.toasts.last(), Some("Copied the CREATE script of orders"));
        window.wait();
        assert_eq!(window.copied.as_deref(), Some("CREATE TABLE orders"));
        assert_eq!(window.app.to_copy, None, "it is copied once");
        answer_script(&mut window, asked[0].0, Err("Your user may not read this definition."));
        assert_eq!(
            window.app.toasts.last(),
            Some("No CREATE script of totals: Your user may not read this definition.")
        );
        assert_eq!(window.app.to_copy, None);
        assert_eq!(window.app.tabs.len(), tabs);
    }

    /// The script names no database, so its tab must be on the right one.
    #[test]
    fn a_mysql_script_opens_in_the_database_of_its_object() {
        let mut window = window();
        window.app.connections[0].engine = Engine::MySql;

        for (database, wanted) in [("", "public"), ("db", "public"), ("PUBLIC", "PUBLIC")] {
            let mut cache = crate::ui::app::SchemaCache::default();
            cache.schemas.push(SchemaNode {
                name: "public".into(),
                ..Default::default()
            });
            let meta = window.app.meta.as_mut().unwrap();
            meta.database = database.into();
            let key = (meta.connection.clone(), database.to_owned());
            window.app.caches.insert(key, cache);
            window
                .app
                .request_script("public", ScriptOf::Table("orders".into()), true);
            let asked = scripts(&mut window);
            answer_script(&mut window, asked[0].0, Ok("CREATE TABLE orders"));
            assert_eq!(window.app.active_tab().unwrap().database, wanted, "{database:?}");
            window.app.activate(0);
            window.app.tabs.truncate(2);
            window.app.meta.as_mut().unwrap().state = SessionState::Ready;
            sent(&mut window);
        }
    }

    #[test]
    fn a_script_is_not_waited_for_when_its_session_is_parked_away() {
        let mut window = window();
        window
            .app
            .request_script("public", ScriptOf::View("totals".into()), true);
        let asked = scripts(&mut window);
        let connection = window.app.connections[0].clone();
        let tabs = window.app.tabs.len();

        for n in 0..20 {
            window.app.open_meta(&connection, format!("other{n}"));
            window.app.meta.as_mut().unwrap().state = SessionState::Ready;
        }

        assert!(window.app.scripts.is_empty());
        assert_eq!(
            window.app.toasts.last(),
            Some("The connection was closed before the script arrived")
        );
        answer_script(&mut window, asked[0].0, Ok("CREATE VIEW totals"));
        assert_eq!(window.app.tabs.len(), tabs);
    }

    #[test]
    fn a_slow_script_and_a_closed_connection_are_told() {
        let mut window = window();
        window
            .app
            .request_script("public", ScriptOf::View("totals".into()), false);
        window.wait();
        assert_eq!(window.app.toasts.last(), None);
        std::thread::sleep(std::time::Duration::from_millis(320));
        window.wait();
        assert_eq!(window.app.toasts.last(), Some("Reading the script…"));

        let asked = scripts(&mut window);
        let connection = window.app.current.clone().unwrap();
        window.app.forget_sessions(&connection);
        assert_eq!(
            window.app.toasts.last(),
            Some("The connection was closed before the script arrived")
        );
        answer_script(&mut window, asked[0].0, Ok("CREATE VIEW totals"));
        assert_eq!(window.app.to_copy, None);
    }

    fn session(window: &Window) -> SessionId {
        window.app.meta.as_ref().unwrap().session
    }

    #[test]
    fn an_open_table_shows_its_indexes_and_foreign_keys() {
        let mut window = window();
        let session = session(&window);
        toggle(&mut window, "orders");
        assert_eq!(asked(&mut window), [(session, "orders".into())], "asked once");
        assert!(window.shows("Loading indexes and keys…"));
        assert!(window.shows("user_id"), "the columns do not wait");
        assert!(!window.shows(icon::LINK_SIMPLE));

        answer(&mut window, session, "orders", Ok(detail()));
        assert!(!window.shows("Loading indexes and keys…"));
        assert!(window.shows("Indexes") && window.shows("Foreign keys"));
        assert!(!window.shows("orders_pk"), "closed at first");
        let links = |window: &Window| window.texts.iter().filter(|(t, _)| t == icon::LINK_SIMPLE).count();
        assert_eq!(links(&window), 2, "the group and the column user_id");

        window.click_at(window.place("Indexes").center());
        assert!(window.shows("orders_pk") && window.shows("(id) primary key"));
        assert!(window.shows("orders_words") && window.shows("(note, id DESC) gin invalid"));
        assert!(!window.shows("orders_user"));
        window.click_at(window.place("Indexes").center());
        assert!(!window.shows("orders_pk"));

        window.click_at(window.place("Foreign keys").center());
        assert!(window.shows("user_id → users.id"));
        toggle(&mut window, "orders");
        assert!(!window.shows("Indexes"));
        toggle(&mut window, "orders");
        assert!(window.shows("orders_user"), "the group is still open");
        assert_eq!(asked(&mut window), [], "it is known now");
    }

    #[test]
    fn a_click_on_a_foreign_key_opens_its_table() {
        let mut window = window();
        let session = session(&window);
        toggle(&mut window, "orders");
        answer(&mut window, session, "orders", Ok(detail()));
        window.click_at(window.place("Foreign keys").center());
        window.click_at(window.place("orders_user").center());
        let tab = window.app.active_tab().unwrap();
        assert!(matches!(&tab.kind, TabKind::Table { schema, table } if schema == "public" && table == "users"));
        assert!(tab.view.filters.is_empty());
    }

    #[test]
    fn only_the_name_of_an_index_can_be_copied() {
        let mut window = window();
        let session = session(&window);
        toggle(&mut window, "orders");
        answer(&mut window, session, "orders", Ok(detail()));
        window.click_at(window.place("Indexes").center());
        window.menu_at(window.place("orders_words").center());
        window.click_at(window.place("Copy name").center());
        assert_eq!(window.copied.as_deref(), Some("orders_words"));
    }

    #[test]
    fn a_table_without_indexes_or_keys_shows_no_groups() {
        let mut window = window();
        let session = session(&window);
        toggle(&mut window, "orders");
        answer(&mut window, session, "orders", Ok(TableDetail::default()));
        assert!(window.shows("user_id"));
        assert!(!window.shows("Indexes") && !window.shows("Foreign keys"));
        assert!(!window.shows("Loading indexes and keys…"));
        assert_eq!(asked(&mut window), [(session, "orders".into())]);
    }

    #[test]
    fn an_error_is_shown_and_asked_again() {
        let mut window = window();
        let session = session(&window);
        toggle(&mut window, "orders");
        answer(
            &mut window,
            session,
            "orders",
            Err("Another session is changing this table."),
        );
        assert!(window.shows("Another session is changing this table."));
        assert!(window.shows("user_id"), "the columns stay");
        asked(&mut window);
        window.wait();
        assert_eq!(asked(&mut window), [], "not by itself");

        window.click_at(window.place("Retry").center());
        assert_eq!(asked(&mut window), [(session, "orders".into())]);
        answer(&mut window, session, "orders", Err("Still locked."));
        toggle(&mut window, "orders");
        toggle(&mut window, "orders");
        assert_eq!(asked(&mut window), [(session, "orders".into())]);
        answer(&mut window, session, "orders", Ok(detail()));
        assert!(window.shows("Indexes") && !window.shows("Still locked."));
    }

    #[test]
    fn a_closed_session_does_not_leave_a_table_waiting() {
        let mut window = window();
        let old = session(&window);
        toggle(&mut window, "orders");
        assert_eq!(asked(&mut window), [(old, "orders".into())]);

        // Another session for the same database, as after many switches.
        let new = window.app.next_id();
        window.app.meta.as_mut().unwrap().session = new;
        window.wait();
        assert_eq!(asked(&mut window), [(new, "orders".into())]);

        answer(&mut window, old, "orders", Ok(detail()));
        assert!(!window.shows("Indexes"), "nobody waits for the old one");
        answer(&mut window, new, "orders", Ok(detail()));
        assert!(window.shows("Indexes"));
    }

    #[test]
    fn a_refresh_keeps_what_is_open_and_asks_only_for_that() {
        let mut window = window();
        let session = session(&window);
        toggle(&mut window, "orders");
        toggle(&mut window, "users");
        answer(&mut window, session, "orders", Ok(detail()));
        answer(&mut window, session, "users", Ok(TableDetail::default()));
        window.click_at(window.place("Indexes").center());
        toggle(&mut window, "users");
        asked(&mut window);

        let objects = window
            .app
            .cache_mut()
            .unwrap()
            .schema_mut("public")
            .unwrap()
            .objects
            .take();
        window.app.refresh_tree();
        window.wait();
        assert_eq!(asked(&mut window), [], "its tables are not known yet");
        window.app.handle_event(Event::Objects {
            session,
            schema: "public".into(),
            result: Ok(objects.unwrap()),
        });
        window.wait();
        assert_eq!(asked(&mut window), [(session, "orders".into())]);
        answer(&mut window, session, "orders", Ok(detail()));
        assert!(window.shows("orders_pk"), "the group is still open");
    }

    #[test]
    fn an_answer_from_before_a_refresh_does_not_stay() {
        let mut window = window();
        let session = session(&window);
        toggle(&mut window, "orders");
        window.app.refresh_tree();
        window.app.load_detail("public", "orders");
        answer(&mut window, session, "orders", Ok(TableDetail::default()));
        answer(&mut window, session, "orders", Ok(detail()));
        assert_eq!(window.app.cache().unwrap().foreign_keys_of("public", "orders").len(), 1);
    }

    #[test]
    fn views_are_asked_only_where_they_can_have_indexes() {
        let mut window = window();
        let session = session(&window);
        toggle(&mut window, "totals");
        assert_eq!(asked(&mut window), [(session, "totals".into())]);

        window.app.connections[0].engine = Engine::MySql;
        window.app.cache_mut().unwrap().details.clear();
        window.wait();
        assert_eq!(asked(&mut window), []);
        assert!(!window.shows("Loading indexes and keys…"));
    }

    #[test]
    fn long_names_leave_room_for_the_counts() {
        let mut window = window();
        window.tree = Some(180.0);
        window.wait();
        let session = session(&window);
        toggle(&mut window, "orders");
        let mut long = detail();
        long.indexes[0].name = "a_very_long_name_".repeat(8);
        long.foreign_keys[0].name = "another_long_name_".repeat(8);
        answer(&mut window, session, "orders", Ok(long));
        window.click_at(window.place("Indexes").center());
        window.click_at(window.place("Foreign keys").center());

        for count in ["12.3k", "2", "1"] {
            let place = window.place(count);
            assert!(place.right() <= 180.0 && place.left() > 100.0, "{count}: {place:?}");
        }
    }

    #[test]
    fn hints_say_everything() {
        let detail = detail();
        assert_eq!(
            index_hint(&detail.indexes[1]),
            "orders_words\n(note, id DESC) gin invalid\nincludes user_id\nonly rows where (id > 3)"
        );
        let mut key = detail.foreign_keys[0].clone();
        assert_eq!(foreign_key_text(&key, "public"), "user_id → users.id");
        key.columns.push("b".into());
        key.ref_columns.push("c".into());
        key.on_update = Some("set null".into());
        let text = foreign_key_text(&key, "other");
        assert_eq!(text, "(user_id, b) → public.users (id, c)");
        assert_eq!(
            foreign_key_hint(&key, &text),
            "orders_user\n(user_id, b) → public.users (id, c)\non delete cascade\non update set null"
        );
    }

    #[test]
    fn prefers_substrings_and_matches_in_order_as_a_fallback() {
        let names = ["DailyTotals", "order_tickets", "audit_transactions", "tracking"];
        let substring = name_matcher("tic", names.into_iter());
        assert!(substring("order_tickets", "tic"));
        assert!(!substring("audit_transactions", "tic"));

        let subsequence = name_matcher("dtt", names.into_iter());
        assert!(subsequence("DailyTotals", "dtt"));
        assert!(subsequence("audit_transactions", "dtt"));
        assert!(!subsequence("tracking", "dtt"));
        assert!(!subsequence("TTD", "dtt"));
    }

    #[test]
    fn matches_unicode_and_requires_repeated_characters() {
        let names = ["École_Nombre", "École", "étudiants"];
        let matcher = name_matcher("énb", names.into_iter());
        assert!(matcher("École_Nombre", "énb"));
        assert!(!matcher("École", "énb"));
        assert!(!matcher("étudiants", "énb"));

        let repeated = name_matcher("aaa", ["AXA"].into_iter());
        assert!(!repeated("AXA", "aaa"));
        assert!(repeated("AxAyA", "aaa"));
    }

    #[test]
    fn formats_row_counts() {
        assert_eq!(format_count(12), "12");
        assert_eq!(format_count(1_000), "1k");
        assert_eq!(format_count(12_345), "12.3k");
        assert_eq!(format_count(2_500_000), "2.5M");
        assert_eq!(format_count(-1), "");
    }
}
