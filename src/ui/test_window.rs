//! The window below its top bar, for tests: driven by real key presses and
//! clicks, and read from what it draws.

use egui::{Color32, Event, Key, Modifiers, Pos2, Rect, Shape, Vec2};
use tokio::sync::mpsc::UnboundedReceiver;

use super::app::App;
use super::app::tests::{app_with_table, finish_run};
use super::editor::{self, EditorState, RunRequest};
use super::find_bar::editor_id;
use crate::config::TestDir;
use crate::theme;
use crate::worker::Command;

pub const NONE: Modifiers = Modifiers::NONE;
pub const CTRL: Modifiers = Modifiers {
    ctrl: true,
    command: true,
    ..Modifiers::NONE
};

/// The part of the window below the top bar, driven by real input.
pub struct Window {
    pub app: App,
    pub commands: UnboundedReceiver<Command>,
    pub ctx: egui::Context,
    /// What the last frame asked of the window.
    pub asked: Vec<egui::ViewportCommand>,
    /// The text that was copied last.
    pub copied: Option<String>,
    pub size: Vec2,
    /// Shows the tree on the left, with this width.
    pub tree: Option<f32>,
    time: f64,
    /// Every text of the last frame, and where it is.
    pub texts: Vec<(String, Rect)>,
    /// Where matches are marked.
    pub marks: Vec<Rect>,
    pub temp: TestDir,
}

impl Window {
    pub fn new(sql: &str) -> Self {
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
            tree: None,
            time: 0.0,
            asked: Vec::new(),
            copied: None,
            texts: Vec::new(),
            marks: Vec::new(),
            temp,
        };
        window.wait();
        window
    }

    pub fn frame(&mut self, mut events: Vec<Event>, modifiers: Modifiers) {
        events.insert(0, Event::ModifiersChanged(modifiers));
        self.input(egui::RawInput {
            events,
            ..Default::default()
        });
    }

    /// The user closes the window. Returns whether it closes.
    pub fn close(&mut self) -> bool {
        let mut input = egui::RawInput::default();
        let viewport = input.viewports.entry(egui::ViewportId::ROOT).or_default();
        viewport.events.push(egui::ViewportEvent::Close);
        self.input(input);
        !self.asked.contains(&egui::ViewportCommand::CancelClose)
    }

    pub fn input(&mut self, input: egui::RawInput) {
        self.time += 0.05;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            time: Some(self.time),
            ..input
        };
        let app = &mut self.app;
        let tree = self.tree;
        let mut output = self.ctx.run_ui(input, |ui| {
            app.before_drawing(ui.ctx());

            if let Some(width) = tree {
                egui::Panel::left("tree")
                    .exact_size(width)
                    .show(ui, |ui| crate::ui::tree::show(ui, app));
            }

            egui::CentralPanel::default().show(ui, |ui| crate::ui::center(ui, app));
            crate::ui::dialogs::show(ui.ctx(), app);
        });
        output.textures_delta.clear();

        for command in &output.platform_output.commands {
            if let egui::OutputCommand::CopyText(text) = command {
                self.copied = Some(text.clone());
            }
        }

        self.asked = output.viewport_output[&egui::ViewportId::ROOT].commands.clone();
        self.texts.clear();
        self.marks.clear();
        let color = self.app.palette.find_match;

        for clipped in &output.shapes {
            collect_texts(&clipped.shape, &mut self.texts);
            collect_marks(&clipped.shape, color, &mut self.marks);
        }
    }

    pub fn wait(&mut self) {
        for _ in 0..3 {
            self.frame(Vec::new(), NONE);
        }
    }

    pub fn press(&mut self, modifiers: Modifiers, key: Key) {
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

    pub fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.frame(vec![Event::Text(c.into())], NONE);
        }

        self.frame(Vec::new(), NONE);
    }

    /// Turns the wheel up over a place, and lets the bar come to rest.
    pub fn wheel(&mut self, pos: Pos2, up: f32) {
        self.frame(
            vec![
                Event::PointerMoved(pos),
                Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, up),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: NONE,
                },
            ],
            NONE,
        );
        self.rest();
    }

    /// Lets scrolling come to rest.
    pub fn rest(&mut self) {
        for _ in 0..60 {
            self.frame(Vec::new(), NONE);
        }
    }

    pub fn click_at(&mut self, pos: Pos2) {
        self.click_with(egui::PointerButton::Primary, pos);
    }

    /// Opens the menu of what is there.
    pub fn menu_at(&mut self, pos: Pos2) {
        self.click_with(egui::PointerButton::Secondary, pos);
    }

    fn click_with(&mut self, button: egui::PointerButton, pos: Pos2) {
        for pressed in [true, false] {
            self.frame(
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button,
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
    pub fn button(&self, label: &str) -> Rect {
        let place = self
            .texts
            .iter()
            .find(|(text, rect)| text == label && rect.top() > 72.0);
        place.unwrap_or_else(|| panic!("no {label:?}")).1
    }

    pub fn click(&mut self, label: &str) {
        self.click_at(self.button(label).center());
    }

    /// Where a text is that ends like this. An icon can stand before it.
    pub fn place(&self, end: &str) -> Rect {
        let place = self.texts.iter().find(|(text, _)| text.ends_with(end));
        place.unwrap_or_else(|| panic!("no {end:?} in {:?}", self.texts)).1
    }

    /// Runs a query that does not end.
    pub fn run(&mut self) {
        self.app.run_sql("SELECT 1".into(), 1, false);
        finish_run(&mut self.app);
        self.app.run_sql("SELECT 1".into(), 1, false);
        assert!(self.app.active_tab().unwrap().is_running());
        self.cancelled();
    }

    pub fn shows(&self, wanted: &str) -> bool {
        self.texts.iter().any(|(text, _)| text == wanted)
    }

    pub fn editor(&mut self) -> &mut EditorState {
        &mut self.app.active_tab_mut().unwrap().editor
    }

    pub fn text(&mut self) -> String {
        self.editor().text.clone()
    }

    /// The selected characters: start and end.
    pub fn selection(&mut self) -> (usize, usize) {
        let (a, b) = self.editor().cursor;
        (a.min(b), a.max(b))
    }

    pub fn select(&mut self, start: usize, end: usize) {
        let id = self.editor_id();
        let ctx = self.ctx.clone();
        self.editor().cursor = (end, start);
        editor::focus(&ctx, id, self.editor());
        self.wait();
    }

    pub fn editor_id(&self) -> egui::Id {
        editor_id(self.app.active_tab().unwrap().id)
    }

    pub fn focused(&self) -> Option<egui::Id> {
        self.ctx.memory(|m| m.focused())
    }

    pub fn sql(&mut self) -> String {
        self.app.requested_sql(RunRequest::Current).unwrap().0
    }

    /// Whether a cancel was sent since the last call.
    pub fn cancelled(&mut self) -> bool {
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
