#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use dbfinch::config::{APP_ID, APP_NAME, AppDirs};
use dbfinch::theme::{self, Palette};
use dbfinch::ui::App;

fn main() -> eframe::Result {
    let dirs = AppDirs::from_env();
    let migration_error = dirs.migrate_legacy().err();
    dirs.ensure();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            .with_app_id(APP_ID)
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([720.0, 420.0])
            .with_icon(icon()),
        renderer: renderer(),
        persist_window: true,
        persistence_path: Some(dirs.window_state()),
        ..Default::default()
    };

    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| {
            theme::install_fonts(&cc.egui_ctx);
            theme::apply(&cc.egui_ctx, &Palette::dark());
            theme::apply(&cc.egui_ctx, &Palette::light());
            let mut app = App::new(&cc.egui_ctx, dirs);
            if let Some(error) = migration_error {
                app.toasts.show(format!("Could not move some legacy settings: {error}"));
            }
            Ok(Box::new(app))
        }),
    )
}

fn icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png")).unwrap_or_default()
}

#[cfg(feature = "wgpu")]
fn renderer() -> eframe::Renderer {
    eframe::Renderer::Wgpu
}

#[cfg(not(feature = "wgpu"))]
fn renderer() -> eframe::Renderer {
    eframe::Renderer::Glow
}
