//! The schema tree: schemas → tables and views → columns. Lazy per schema.

use egui::{RichText, Ui, Vec2};
use egui_phosphor::regular as icon;

use crate::db::{ColumnInfo, ObjectKind};
use crate::theme;

use super::app::{App, SessionState};
use super::connections::ConnectionForm;
use super::dialogs::Dialog;
use super::widgets;

enum TreeAction {
    ToggleSchema(String),
    ToggleTable(String, String),
    Open(String, String),
    SelectTop(String, String),
    Copy(String),
}

pub fn show(ui: &mut Ui, app: &mut App) {
    let palette = app.palette;

    if app.connections.is_empty() {
        if widgets::empty_state(
            ui,
            &palette,
            icon::DATABASE,
            "No connections yet",
            Some("Add connection"),
        ) {
            app.dialogs
                .push(Dialog::Connection(Box::new(ConnectionForm::new_connection())));
        }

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
                .hint_text("Filter tables")
                .frame(egui::Frame::NONE)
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

    let Some(cache) = app.cache() else {
        return;
    };
    let filter = app.tree_filter.to_lowercase();
    let matching = !filter.is_empty();
    let matches_name = name_matcher(
        &filter,
        cache
            .schemas
            .iter()
            .flat_map(|schema| schema.objects.iter().flatten())
            .map(|object| object.name.as_str()),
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

            // While filtering, hide schemas with nothing that matches.
            if matching && schema.objects.is_some() && visible.peek().is_none() {
                continue;
            }

            let showing_objects = schema.expanded || matching;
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
                });

                if expanded {
                    if schema.columns.is_none() {
                        ui.horizontal(|ui| {
                            ui.add_space(56.0);
                            ui.add(egui::Spinner::new().size(12.0));
                        });
                    }

                    for column in columns {
                        column_row(ui, &palette, column);
                    }
                }
            }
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
            TreeAction::ToggleTable(schema, table) => {
                if let Some(node) = app.cache_mut().and_then(|c| c.schema_mut(&schema))
                    && !node.expanded_tables.remove(&table)
                {
                    node.expanded_tables.insert(table);
                }
            }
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

/// Case-insensitive `contains` that does not allocate for ASCII names.
/// `needle` is already lowercase.
fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }

    if haystack.is_ascii() && needle.is_ascii() {
        return haystack
            .as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()));
    }

    haystack.to_lowercase().contains(needle)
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
                app.dialogs
                    .push(Dialog::Connection(Box::new(ConnectionForm::new_connection())));
            }
        });
    });

    if let Some(id) = chosen {
        app.select_connection(&id);
    }
}

fn column_row(ui: &mut Ui, palette: &theme::Palette, column: &ColumnInfo) {
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), theme::ROW_HEIGHT - 2.0),
        egui::Sense::hover(),
    );

    if !ui.is_rect_visible(rect) {
        return;
    }

    let painter = ui.painter_at(rect);
    let y = rect.center().y;
    let x = rect.left() + 8.0 + 2.0 * 16.0 + 18.0;

    let (glyph, color) = if column.primary_key {
        (icon::KEY, palette.env_color(crate::config::EnvTag::Staging))
    } else {
        (icon::DOT_OUTLINE, palette.text_faint)
    };
    painter.text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        glyph,
        egui::FontId::proportional(12.0),
        color,
    );

    let name = painter.layout_no_wrap(column.name.clone(), egui::FontId::proportional(12.5), palette.text);
    let name_width = name.size().x;
    painter.galley(egui::pos2(x + 18.0, y - name.size().y / 2.0), name, palette.text);

    let null = if column.nullable { "" } else { " not null" };
    painter.text(
        egui::pos2(x + 18.0 + name_width + 8.0, y),
        egui::Align2::LEFT_CENTER,
        format!("{}{null}", column.type_name),
        egui::FontId::proportional(11.5),
        palette.text_faint,
    );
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
    use super::{format_count, name_matcher};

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
