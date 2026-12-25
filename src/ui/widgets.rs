//! Small shared widgets: icon buttons, badges, dots, toasts.

use std::time::{Duration, Instant};

use egui::{Color32, CornerRadius, Response, RichText, Sense, Stroke, Ui, Vec2};

use crate::theme::{self, Palette};

/// A flat icon button with a tooltip and clear hover/pressed states.
pub fn icon_button(ui: &mut Ui, icon: &str, tooltip: &str) -> Response {
    let button = egui::Button::new(RichText::new(icon).size(15.0))
        .frame(false)
        .min_size(Vec2::splat(26.0))
        .corner_radius(CornerRadius::same(theme::RADIUS));
    ui.add(button).on_hover_text(tooltip)
}

/// A flat button with an icon and a label.
pub fn tool_button(ui: &mut Ui, icon: &str, label: &str, tooltip: &str) -> Response {
    let button = egui::Button::new(format!("{icon}  {label}"))
        .frame(false)
        .min_size(Vec2::new(0.0, 26.0))
        .corner_radius(CornerRadius::same(theme::RADIUS));
    ui.add(button).on_hover_text(tooltip)
}

/// The main call to action in a dialog: filled with the accent color.
pub fn primary_button(ui: &mut Ui, palette: &Palette, label: &str) -> Response {
    let button = egui::Button::new(RichText::new(label).color(Color32::WHITE))
        .fill(palette.accent)
        .min_size(Vec2::new(88.0, 28.0))
        .corner_radius(CornerRadius::same(theme::RADIUS));
    ui.add(button)
}

pub fn danger_button(ui: &mut Ui, palette: &Palette, label: &str) -> Response {
    let button = egui::Button::new(RichText::new(label).color(Color32::WHITE))
        .fill(palette.env_color(crate::config::EnvTag::Prod))
        .min_size(Vec2::new(88.0, 28.0))
        .corner_radius(CornerRadius::same(theme::RADIUS));
    ui.add(button)
}

pub fn secondary_button(ui: &mut Ui, label: &str) -> Response {
    let button = egui::Button::new(label)
        .min_size(Vec2::new(88.0, 28.0))
        .corner_radius(CornerRadius::same(theme::RADIUS));
    ui.add(button)
}

/// A filled dot, as in the connection list and on tabs.
pub fn dot(ui: &mut Ui, color: Color32, size: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size + 4.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), size / 2.0, color);
    response
}

/// A small rounded label, for example READ-ONLY.
pub fn badge(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) -> Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), theme::medium(10.5), fg);
    let padding = Vec2::new(7.0, 3.0);
    let (rect, response) = ui.allocate_exact_size(galley.size() + padding * 2.0, Sense::click());
    ui.painter()
        .rect(rect, CornerRadius::same(4), bg, Stroke::NONE, egui::StrokeKind::Inside);
    ui.painter().galley(rect.min + padding, galley, fg);
    response
}

pub fn muted(ui: &mut Ui, palette: &Palette, text: impl Into<String>) -> Response {
    ui.label(RichText::new(text.into()).color(palette.text_muted))
}

pub fn section_label(ui: &mut Ui, palette: &Palette, text: &str) -> Response {
    ui.label(RichText::new(text).font(theme::medium(11.5)).color(palette.text_muted))
}

/// A 1 px separator in the border color.
pub fn hairline(ui: &mut Ui, palette: &Palette) {
    let rect = ui.available_rect_before_wrap();
    let y = rect.top();
    ui.painter().hline(rect.x_range(), y, Stroke::new(1.0, palette.border));
    ui.add_space(1.0);
}

/// An empty state: one line of text and one clear action.
pub fn empty_state(ui: &mut Ui, palette: &Palette, icon: &str, text: &str, action: Option<&str>) -> bool {
    let mut clicked = false;
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() / 2.0 - 60.0).max(16.0));
        ui.label(RichText::new(icon).size(32.0).color(palette.text_faint));
        ui.add_space(8.0);
        ui.label(RichText::new(text).color(palette.text_muted));

        if let Some(action) = action {
            ui.add_space(8.0);
            clicked = primary_button(ui, palette, action).clicked();
        }
    });
    clicked
}

pub struct Toast {
    text: String,
    until: Instant,
}

#[derive(Default)]
pub struct Toasts {
    items: Vec<Toast>,
}

const TOAST_TIME: Duration = Duration::from_millis(1800);

impl Toasts {
    pub fn show(&mut self, text: impl Into<String>) {
        self.items.push(Toast {
            text: text.into(),
            until: Instant::now() + TOAST_TIME,
        });
    }

    #[cfg(test)]
    pub(crate) fn last(&self) -> Option<&str> {
        self.items.last().map(|toast| toast.text.as_str())
    }

    pub fn draw(&mut self, ctx: &egui::Context, palette: &Palette) {
        let now = Instant::now();
        self.items.retain(|t| t.until > now);

        if self.items.is_empty() {
            return;
        }

        let soonest = self.items.iter().map(|t| t.until).min().unwrap_or(now);
        ctx.request_repaint_after(soonest.saturating_duration_since(now));

        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, Vec2::new(-16.0, -40.0))
            .order(egui::Order::Tooltip)
            .interactable(false)
            .show(ctx, |ui| {
                for toast in &self.items {
                    egui::Frame::new()
                        .fill(if palette.dark {
                            Color32::from_rgb(0x43, 0x45, 0x4a)
                        } else {
                            Color32::from_rgb(0x2b, 0x2d, 0x30)
                        })
                        .corner_radius(CornerRadius::same(theme::RADIUS))
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .shadow(ui.visuals().popup_shadow)
                        .show(ui, |ui| {
                            ui.label(RichText::new(&toast.text).color(Color32::WHITE));
                        });
                    ui.add_space(6.0);
                }
            });
    }
}
