//! The connection form (add, edit, duplicate, paste a URL, test) and the
//! connection picker in the top bar.

use std::net::IpAddr;

use egui::{RichText, Ui, Vec2};
use egui_phosphor::regular as icon;

use crate::config::{self, Connection, Engine, EnvTag, TlsMode};
use crate::db::DbError;
use crate::secrets;
use crate::theme::{self, Palette};
use crate::worker::Command;

use super::app::{APPLYING, App, TestState};
use super::dialogs::Dialog;
use super::widgets;

pub struct ConnectionForm {
    pub draft: Connection,
    pub is_new: bool,
    /// The connection as it was when the form opened.
    original: Connection,
    pub password: String,
    pub password_edited: bool,
    pub has_saved_password: bool,
    pub url_text: String,
    pub url_error: Option<String>,
    pub test_id: Option<u64>,
    pub error: Option<String>,
    pub unlock_open: bool,
    pub unlock_text: String,
    pub show_password: bool,
    advanced_open: bool,
}

impl ConnectionForm {
    pub fn new_connection() -> Self {
        let draft = Connection {
            name: String::new(),
            ..Default::default()
        };
        Self::from(draft, true, false)
    }

    pub fn edit(connection: &Connection) -> Self {
        let saved = secrets::load_password(&connection.id).ok().flatten().is_some();
        Self::from(connection.clone(), false, saved)
    }

    pub fn duplicate(connection: &Connection) -> Self {
        let mut draft = connection.clone();
        draft.id = config::new_id();
        draft.name = format!("{} (copy)", connection.name);
        draft.enabled = true;
        if draft.env == EnvTag::Prod {
            draft.read_only = true;
        }
        // The copy has no password of its own yet.
        let mut form = Self::from(draft, true, false);
        form.password = secrets::load_password(&connection.id)
            .ok()
            .flatten()
            .unwrap_or_default();
        form.password_edited = !form.password.is_empty();
        form
    }

    fn from(draft: Connection, is_new: bool, has_saved_password: bool) -> Self {
        let plain = Connection::default();
        Self {
            // Settings that differ from the usual ones must not be hidden.
            advanced_open: draft.tls != plain.tls || draft.probe_port || !draft.probe_hint.is_empty(),
            original: draft.clone(),
            draft,
            is_new,
            password: String::new(),
            password_edited: false,
            has_saved_password,
            url_text: String::new(),
            url_error: None,
            test_id: None,
            error: None,
            unlock_open: false,
            unlock_text: String::new(),
            show_password: false,
        }
    }

    fn protected(&self) -> bool {
        self.original.env == EnvTag::Prod || self.draft.env == EnvTag::Prod
    }

    /// The name to type to unlock: the saved one, so renaming cannot skip it.
    fn unlock_name(&self) -> &str {
        if self.is_new || self.original.name.is_empty() {
            self.name()
        } else {
            &self.original.name
        }
    }

    /// The name to save: the host when none was typed.
    fn name(&self) -> &str {
        match self.draft.name.trim() {
            "" => self.draft.host.trim(),
            name => name,
        }
    }

    /// Something was typed that Esc would throw away.
    pub fn is_dirty(&self) -> bool {
        self.password_edited || self.draft != self.original
    }

    fn fill_from_url(&mut self) {
        match config::parse_connection_url(&self.url_text) {
            Ok(parsed) => {
                self.draft.engine = parsed.engine;
                self.draft.host = parsed.host.clone();
                self.draft.port = parsed.port;
                self.draft.database = parsed.database;
                self.draft.user = parsed.user;
                self.draft.tls.mode = parsed.tls_mode;

                if self.draft.name.trim().is_empty() {
                    let short = match parsed.host.parse::<IpAddr>() {
                        Ok(_) => None,
                        Err(_) => parsed.host.split('.').next(),
                    };
                    self.draft.name = short.unwrap_or(&parsed.host).to_owned();
                }

                self.advanced_open |= self.draft.tls != Connection::default().tls;

                if let Some(password) = parsed.password {
                    self.password = password;
                    self.password_edited = true;
                }

                // The URL holds a password; do not keep it on screen.
                self.url_text.clear();
                self.url_error = None;
            }
            Err(error) => self.url_error = Some(error),
        }
    }
}

/// What the form wants after this frame.
pub enum FormResult {
    Open,
    Cancel,
    Saved(String),
}

const FIELD_WIDTH: f32 = 380.0;

fn field_label(ui: &mut Ui, palette: &Palette, text: &str) {
    ui.label(RichText::new(text).color(palette.text_muted));
}

pub fn show_form(ui: &mut Ui, app: &mut App, form: &mut ConnectionForm) -> FormResult {
    let palette = app.palette;
    let mut result = FormResult::Open;

    ui.set_width(520.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(if form.is_new {
                "New connection"
            } else {
                "Edit connection"
            })
            .font(theme::medium(16.0)),
        );
    });
    ui.add_space(12.0);

    // Paste a URL.
    ui.horizontal(|ui| {
        let hide = !form.url_text.is_empty() && !form.show_password;
        let edit = egui::TextEdit::singleline(&mut form.url_text)
            .hint_text("Paste a URL: postgres://user:password@host/db")
            .password(hide)
            .desired_width(410.0);
        let response = ui.add(edit);

        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !form.url_text.is_empty() {
            form.fill_from_url();
        }

        if ui
            .add_enabled(!form.url_text.trim().is_empty(), egui::Button::new("Fill"))
            .on_hover_text("Fill the form from the URL. The password goes to Windows Credential Manager.")
            .clicked()
        {
            form.fill_from_url();
        }
    });

    if let Some(error) = &form.url_error {
        ui.label(RichText::new(error).color(palette.error));
    }

    ui.add_space(12.0);

    let old_engine = form.draft.engine;
    let old_env = form.draft.env;
    let before = form.draft.clone();
    let password_before = form.password_edited.then(|| form.password.clone());

    // The buttons stay visible on small windows and large scaling.
    let message_room = if form.error.is_some() || form.test_id.is_some() {
        110.0
    } else {
        0.0
    };
    let max_height = (ui.ctx().content_rect().height() - 220.0 - message_room).max(160.0);
    egui::ScrollArea::vertical().max_height(max_height).show(ui, |ui| {
        let grid = |id: &str| {
            egui::Grid::new(id.to_owned())
                .num_columns(2)
                .spacing(Vec2::new(12.0, 8.0))
                .min_col_width(110.0)
        };

        grid("connection-server").show(ui, |ui| server_fields(ui, &palette, form));

        ui.add_space(10.0);
        widgets::section_label(ui, &palette, "SAFETY");
        grid("connection-safety").show(ui, |ui| safety_fields(ui, &palette, form));

        ui.add_space(10.0);
        let heading = RichText::new("ADVANCED")
            .font(theme::medium(11.5))
            .color(palette.text_muted);
        let advanced = egui::CollapsingHeader::new(heading)
            .id_salt("connection-advanced")
            .open(Some(form.advanced_open))
            .show_unindented(ui, |ui| {
                grid("connection-advanced-fields").show(ui, |ui| advanced_fields(ui, &palette, form));
            });

        if advanced.header_response.clicked() {
            form.advanced_open = !form.advanced_open;
        }

        if form.draft.engine != old_engine && form.draft.port == old_engine.default_port() {
            form.draft.port = form.draft.engine.default_port();
        }

        if form.draft.env != old_env {
            if form.draft.env != EnvTag::Local {
                form.draft.tls.trust_server_cert = false;
            }

            if form.draft.env == EnvTag::Prod {
                form.draft.read_only = true;
            }
        }

        ui.add_space(12.0);
    });

    // A test result is about the settings it ran with.
    let edited =
        form.draft != before || (form.password_edited && password_before.as_deref() != Some(form.password.as_str()));

    if edited && let Some(id) = form.test_id.take() {
        app.tests.remove(&id);
    }

    // Test result.
    if let Some(id) = form.test_id {
        match app.tests.get(&id).and_then(|t| t.result.as_ref()) {
            None => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    widgets::muted(ui, &palette, "Connecting…");
                });
            }
            Some(Ok(info)) => {
                ui.label(
                    RichText::new(format!(
                        "{}  Connected in {} ms, {}",
                        icon::CHECK_CIRCLE,
                        info.elapsed.as_millis(),
                        info.product
                    ))
                    .color(palette.env_color(EnvTag::Local)),
                );
            }
            Some(Err(error)) => {
                let message = error.message.to_lowercase();

                // Its fix is in the section that starts closed.
                if ["certificate", "tls", "ssl"].iter().any(|word| message.contains(word)) {
                    form.advanced_open = true;
                }

                error_box(ui, &palette, &error.message);
            }
        }
    }

    if let Some(error) = &form.error {
        error_box(ui, &palette, error);
    }

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let testing = form
            .test_id
            .is_some_and(|id| app.tests.get(&id).is_some_and(|t| t.result.is_none()));

        if ui
            .add_enabled(
                !testing,
                egui::Button::new(format!("{}  Test connection", icon::PLUGS_CONNECTED)),
            )
            .clicked()
        {
            start_test(app, form);
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if widgets::primary_button(ui, &palette, "Save").clicked() {
                result = save(app, form, false);
            }

            if widgets::secondary_button(ui, "Cancel").clicked() {
                result = FormResult::Cancel;
            }
        });
    });

    result
}

fn server_fields(ui: &mut Ui, palette: &Palette, form: &mut ConnectionForm) {
    field_label(ui, palette, "Name");
    let hint = match form.name() {
        "" => "How it shows in the list".to_owned(),
        host => host.to_owned(),
    };
    ui.add(
        egui::TextEdit::singleline(&mut form.draft.name)
            .hint_text(hint)
            .desired_width(FIELD_WIDTH),
    );
    ui.end_row();

    field_label(ui, palette, "Database type");
    ui.horizontal(|ui| {
        for engine in Engine::ALL {
            ui.selectable_value(&mut form.draft.engine, engine, engine.label());
        }
    });
    ui.end_row();

    field_label(ui, palette, "Host and port");
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(&mut form.draft.host).desired_width(290.0));
        ui.add(egui::DragValue::new(&mut form.draft.port).range(1..=65535).speed(0.0));
    });
    ui.end_row();

    field_label(ui, palette, "User");
    ui.add(egui::TextEdit::singleline(&mut form.draft.user).desired_width(FIELD_WIDTH));
    ui.end_row();

    field_label(ui, palette, "Password");
    ui.horizontal(|ui| {
        let hint = if form.has_saved_password && !form.password_edited {
            "Saved in Credential Manager"
        } else {
            ""
        };
        let response = ui.add(
            egui::TextEdit::singleline(&mut form.password)
                .password(!form.show_password)
                .hint_text(hint)
                .desired_width(310.0),
        );

        if response.changed() {
            form.password_edited = true;
        }

        let eye = if form.show_password { icon::EYE_SLASH } else { icon::EYE };

        if widgets::icon_button(ui, eye, "Show or hide the password").clicked() {
            form.show_password = !form.show_password;
        }

        if form.has_saved_password && widgets::icon_button(ui, icon::TRASH, "Forget the saved password").clicked() {
            form.password.clear();
            form.password_edited = true;
            form.has_saved_password = false;
        }
    });
    ui.end_row();

    field_label(ui, palette, "Database");
    ui.add(
        egui::TextEdit::singleline(&mut form.draft.database)
            .hint_text("Optional: the user's default")
            .desired_width(FIELD_WIDTH),
    );
    ui.end_row();
}

fn safety_fields(ui: &mut Ui, palette: &Palette, form: &mut ConnectionForm) {
    field_label(ui, palette, "Environment");
    ui.horizontal(|ui| {
        for env in EnvTag::ALL {
            ui.spacing_mut().item_spacing.x = 2.0;
            widgets::dot(ui, palette.env_color(env), 8.0);

            if ui.selectable_label(form.draft.env == env, env.label()).clicked() {
                form.draft.env = env;
            }

            ui.add_space(8.0);
        }
    })
    .response
    .on_hover_text("Colors the window. On Prod every write asks first.");
    ui.end_row();

    field_label(ui, palette, "Read-only");
    read_only_row(ui, palette, form);
    ui.end_row();
}

fn advanced_fields(ui: &mut Ui, palette: &Palette, form: &mut ConnectionForm) {
    field_label(ui, palette, "Encryption (TLS)");
    ui.horizontal(|ui| {
        ui.selectable_value(&mut form.draft.tls.mode, TlsMode::Verify, "Encrypt and verify");
        ui.selectable_value(&mut form.draft.tls.mode, TlsMode::Off, "Off");
    });
    ui.end_row();

    if form.draft.tls.mode == TlsMode::Verify {
        let local = form.draft.env == EnvTag::Local;
        field_label(ui, palette, "");
        ui.add_enabled(
            local,
            egui::Checkbox::new(&mut form.draft.tls.trust_server_cert, "Trust server certificate"),
        )
        .on_hover_text("Skips certificate checks. Allowed only on connections tagged Local.")
        .on_disabled_hover_text("Allowed only on connections tagged Local.");
        ui.end_row();

        field_label(ui, palette, "CA file");
        ui.add(
            egui::TextEdit::singleline(&mut form.draft.tls.ca_file)
                .hint_text("Windows store. Or a .pem path, or \"rds\" for Amazon RDS")
                .desired_width(FIELD_WIDTH),
        );
        ui.end_row();

        field_label(ui, palette, "Certificate host");
        ui.add(
            egui::TextEdit::singleline(&mut form.draft.tls.cert_hostname)
                .hint_text("Through a tunnel: the server's real host name")
                .desired_width(FIELD_WIDTH),
        );
        ui.end_row();
    }

    field_label(ui, palette, "Port check");
    ui.checkbox(&mut form.draft.probe_port, "Show whether the port is open");
    ui.end_row();

    field_label(ui, palette, "Recovery hint");
    ui.add(
        egui::TextEdit::singleline(&mut form.draft.probe_hint)
            .hint_text("What to do when the server cannot be reached")
            .desired_width(FIELD_WIDTH),
    )
    .on_hover_text("Saved as plain text. Keep passwords and tokens out of this field.");
    ui.end_row();
}

fn read_only_row(ui: &mut Ui, palette: &Palette, form: &mut ConnectionForm) {
    ui.vertical(|ui| {
        let mut read_only = form.draft.read_only;

        if ui
            .checkbox(&mut read_only, "Only allow reading (SELECT, SHOW, EXPLAIN)")
            .changed()
        {
            if read_only {
                form.draft.read_only = true;
                form.unlock_open = false;
            } else if form.protected() {
                form.unlock_open = true;
                form.unlock_text.clear();
            } else {
                form.draft.read_only = false;
            }
        }

        if form.unlock_open && form.draft.read_only {
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "This is a Prod connection. Type \"{}\" to turn read-only off.",
                    form.unlock_name()
                ))
                .color(palette.env_color(EnvTag::Prod)),
            );
            ui.horizontal(|ui| {
                let response = ui.add(egui::TextEdit::singleline(&mut form.unlock_text).desired_width(260.0));
                let matches = !form.unlock_name().is_empty() && form.unlock_text == form.unlock_name();

                if ui.add_enabled(matches, egui::Button::new("Turn off")).clicked()
                    || (matches && response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                {
                    form.draft.read_only = false;
                    form.unlock_open = false;
                }

                if ui.button("Keep read-only").clicked() {
                    form.unlock_open = false;
                }
            });
        }
    });
}

pub fn error_box(ui: &mut Ui, palette: &Palette, message: &str) {
    egui::Frame::new()
        .fill(palette.error_bg)
        .stroke(egui::Stroke::new(1.0, palette.error.gamma_multiply(0.5)))
        .corner_radius(egui::CornerRadius::same(theme::RADIUS))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.label(RichText::new(icon::WARNING_CIRCLE).color(palette.error));
                ui.add(
                    egui::Label::new(RichText::new(message).color(palette.text))
                        .wrap()
                        .selectable(true),
                );
            });
        });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryHint<'a> {
    Saved(&'a str),
    Loopback,
}

fn recovery_hint<'a>(connection: &'a Connection, error: &DbError) -> Option<RecoveryHint<'a>> {
    if !error.unreachable {
        return None;
    }

    if !connection.probe_hint.trim().is_empty() {
        return Some(RecoveryHint::Saved(&connection.probe_hint));
    }

    let host = connection.host_name();

    (host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback()))
    .then_some(RecoveryHint::Loopback)
}

pub fn connection_failure(
    ui: &mut Ui,
    palette: &Palette,
    connection: Option<&Connection>,
    error: &DbError,
) -> (bool, bool) {
    let hint = connection.and_then(|connection| recovery_hint(connection, error));

    egui::ScrollArea::vertical()
        .id_salt("connection-failure")
        .max_height((ui.available_height() - 72.0).max(24.0))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            error_box(ui, palette, &error.message);

            if let Some(hint) = hint {
                let message = match hint {
                    RecoveryHint::Saved(text) => text,
                    RecoveryHint::Loopback => "Check that the local database or tunnel is running, then reconnect.",
                };
                ui.add_space(4.0);
                ui.add(egui::Label::new(RichText::new(message).color(palette.text_muted)).wrap());
            }
        });

    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        let reconnect = widgets::primary_button(ui, palette, "Reconnect").clicked();

        let copied = if let Some(RecoveryHint::Saved(text)) = hint
            && ui.button("Copy hint").clicked()
        {
            ui.ctx().copy_text(text.to_owned());
            true
        } else {
            false
        };

        (reconnect, copied)
    })
    .inner
}

fn start_test(app: &mut App, form: &mut ConnectionForm) {
    form.error = None;

    if let Err(error) = form.draft.validate() {
        form.error = Some(error);
        return;
    }

    let password = if form.password_edited {
        Some(form.password.clone()).filter(|p| !p.is_empty())
    } else {
        secrets::load_password(&form.draft.id).ok().flatten()
    };
    let request_id = app.next_id();
    let request = crate::db::ConnectRequest {
        ca_path: form.draft.ca_path(&app.dirs),
        connection: form.draft.clone(),
        password,
        database: Some(form.draft.database.clone()).filter(|d| !d.is_empty()),
        timeout: crate::db::CONNECT_TIMEOUT,
    };
    app.tests.insert(request_id, TestState { result: None });
    app.worker.send(Command::Test { request_id, request });

    if let Some(old) = form.test_id.replace(request_id) {
        app.tests.remove(&old);
    }
}

/// Saves the form. If that loses changes to rows, it asks first and the form
/// stays open, unless the user has agreed to it.
pub fn save(app: &mut App, form: &mut ConnectionForm, lose_edits: bool) -> FormResult {
    match try_save(app, form, lose_edits) {
        Ok(Some(id)) => FormResult::Saved(id),
        Ok(None) => FormResult::Open,
        Err(error) => {
            form.error = Some(error);
            FormResult::Open
        }
    }
}

/// `None` when it asked the user first, and nothing was saved.
fn try_save(app: &mut App, form: &mut ConnectionForm, lose_edits: bool) -> Result<Option<String>, String> {
    form.draft.name = form.name().to_owned();
    form.draft.host = form.draft.host.trim().to_owned();
    form.draft.validate()?;

    if app
        .connections
        .iter()
        .any(|c| c.id != form.draft.id && c.name.eq_ignore_ascii_case(&form.draft.name))
    {
        return Err("Another connection already has this name.".into());
    }

    let id = form.draft.id.clone();
    // A new name or color changes nothing for what is open.
    let same_session = !form.password_edited && app.connection(&id).is_some_and(|c| c.same_session(&form.draft));

    if !same_session {
        if app.is_applying_for(&id) {
            return Err(APPLYING.into());
        }

        if !lose_edits && !app.tabs_with_edits(&id).is_empty() {
            form.error = None;
            app.dialogs.push(Dialog::SaveLosesEdits { id });
            return Ok(None);
        }
    }

    if form.password_edited {
        if form.password.is_empty() {
            secrets::delete_password(&form.draft.id)?;
        } else {
            secrets::save_password(&form.draft.id, &form.draft.user, &form.password)?;
        }
    }

    match app.connections.iter_mut().find(|c| c.id == id) {
        Some(existing) => *existing = form.draft.clone(),
        None => app.connections.push(form.draft.clone()),
    }

    // Open sessions still hold the old settings.
    if !same_session {
        app.discard_edits_of(&id);
        app.forget_sessions(&id);
    }

    app.save_connections();
    app.toasts.show(if form.is_new {
        "Connection added"
    } else {
        "Connection saved"
    });
    Ok(Some(id))
}

/// The connection list: a popup under the connection button in the top bar.
pub fn picker(ui: &mut Ui, app: &mut App) {
    let palette = app.palette;
    let current = app.current_connection().cloned();
    let label = match &current {
        Some(connection) => connection.name.clone(),
        None => "Choose a connection".to_owned(),
    };

    let button = ui.add(
        egui::Button::new(RichText::new(format!("{label}   {}", icon::CARET_DOWN)).font(theme::medium(13.0)))
            .frame(false)
            .min_size(Vec2::new(0.0, 28.0)),
    );

    if let Some(connection) = &current {
        let color = connection_color(&palette, connection);
        ui.painter()
            .circle_filled(egui::pos2(button.rect.left() - 8.0, button.rect.center().y), 4.0, color);
    }

    egui::Popup::menu(&button)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_min_width(340.0);
            let connections = app.connections.clone();

            if connections.is_empty() {
                widgets::muted(ui, &palette, "No connections yet.");
            }

            for connection in &connections {
                connection_row(ui, app, connection, &palette);
            }

            ui.separator();

            if ui.button(format!("{}  Add connection…", icon::PLUS)).clicked() {
                app.add_connection();
                ui.close();
            }
        });
}

pub fn connection_color(palette: &Palette, connection: &Connection) -> egui::Color32 {
    match connection.color {
        Some([r, g, b]) => egui::Color32::from_rgb(r, g, b),
        None => palette.env_color(connection.env),
    }
}

fn connection_row(ui: &mut Ui, app: &mut App, connection: &Connection, palette: &Palette) {
    let selected = app.current.as_deref() == Some(connection.id.as_str());
    let probe = app.probes.get(&connection.id).copied();

    let response = ui
        .horizontal(|ui| {
            widgets::dot(ui, connection_color(palette, connection), 8.0);
            let mut text = RichText::new(&connection.name);

            if !connection.enabled {
                text = text.color(palette.text_faint);
            }

            let row = ui.add(
                egui::Button::selectable(selected, text)
                    .min_size(Vec2::new(190.0, 24.0))
                    .right_text(""),
            );
            widgets::muted(ui, palette, connection.engine.label());

            if connection.read_only {
                ui.label(RichText::new(icon::LOCK_SIMPLE).color(palette.text_faint))
                    .on_hover_text("Read-only");
            }

            match probe {
                Some(true) => {
                    port_dot(ui, palette, true, connection);
                }
                Some(false) => {
                    let text = RichText::new("port closed").color(palette.env_color(EnvTag::Prod));
                    let label = ui.label(text);

                    if !connection.probe_hint.is_empty() {
                        label.on_hover_text(&connection.probe_hint);
                    }
                }
                None => {}
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if widgets::icon_button(ui, icon::PENCIL_SIMPLE, "Edit").clicked() {
                    app.dialogs
                        .push(Dialog::Connection(Box::new(ConnectionForm::edit(connection))));
                    ui.close();
                }
            });

            row
        })
        .inner;

    if !connection.enabled {
        response.clone().on_hover_text("Disabled");
    }

    if response.clicked() && connection.enabled {
        app.select_connection(&connection.id);
        ui.close();
    }

    response.context_menu(|ui| {
        if ui.button(format!("{}  Edit…", icon::PENCIL_SIMPLE)).clicked() {
            app.dialogs
                .push(Dialog::Connection(Box::new(ConnectionForm::edit(connection))));
            ui.close();
        }

        if ui.button(format!("{}  Duplicate…", icon::COPY)).clicked() {
            app.dialogs
                .push(Dialog::Connection(Box::new(ConnectionForm::duplicate(connection))));
            ui.close();
        }

        if ui.button(format!("{}  Delete…", icon::TRASH)).clicked() {
            app.dialogs.push(Dialog::DeleteConnection {
                id: connection.id.clone(),
                name: connection.name.clone(),
            });
            ui.close();
        }
    });
}

/// Port indicator: green when open, red with the hint when closed.
pub fn port_dot(ui: &mut Ui, palette: &Palette, up: bool, connection: &Connection) -> egui::Response {
    let color = if up {
        palette.env_color(EnvTag::Local)
    } else {
        palette.env_color(EnvTag::Prod)
    };
    let text = if up {
        format!("Port {} is open", connection.port)
    } else if connection.probe_hint.is_empty() {
        format!("Port {} is closed", connection.port)
    } else {
        format!("Port {} is closed. {}", connection.port, connection.probe_hint)
    };
    widgets::dot(ui, color, 7.0).on_hover_text(text)
}

pub fn delete_connection(app: &mut App, id: &str) {
    app.connections.retain(|c| c.id != id);

    if let Err(error) = secrets::delete_password(id) {
        app.dialogs.push(Dialog::Notice {
            title: "The password is still saved".into(),
            text: format!(
                "{error}\n\nTo remove it yourself, open Credential Manager in Windows, choose Windows Credentials \
                 and remove the entry that ends with {id}."
            ),
        });
    }

    app.forget_sessions(id);

    if app.current.as_deref() == Some(id) {
        app.current = None;
    }

    app.save_connections();
    app.toasts.show("Connection deleted");
}

#[cfg(test)]
mod tests {
    use egui::Key;

    use super::super::test_window::{NONE, Window};
    use super::*;

    fn refused_connection() -> DbError {
        DbError {
            unreachable: true,
            ..DbError::new("Connection refused")
        }
    }

    /// A window with one changed row, and the form of its connection.
    fn form_over_an_edit(change: fn(&mut Connection)) -> Window {
        let mut window = Window::new("SELECT 1");
        window.app.activate(0);
        let tab = &mut window.app.tabs[0];
        let table = &tab.results[0].table;
        tab.edit.as_mut().unwrap().set(table, 0, 1, Some("Bób".into()));
        let mut form = ConnectionForm::edit(&window.app.connections[0]);
        change(&mut form.draft);
        window.app.dialogs.push(Dialog::Connection(Box::new(form)));
        window.wait();
        while window.commands.try_recv().is_ok() {}
        window
    }

    fn changed_rows(window: &Window) -> usize {
        window.app.tabs[0].pending_edits()
    }

    #[test]
    fn saving_a_connection_asks_before_it_loses_changes() {
        for change in [(|c| c.read_only = true) as fn(&mut Connection), |c| {
            c.host = "other.example".into()
        }] {
            let mut window = form_over_an_edit(change);
            let before = window.app.connections[0].clone();
            let session = window.app.tabs[0].session;

            // Cancel goes back to the form, and nothing was saved or closed.
            for escape in [false, true] {
                window.click("Save");
                window.wait();
                assert!(window.shows("Edited but not applied: users (1)"), "{:?}", window.texts);

                if escape {
                    window.press(NONE, Key::Escape);
                } else {
                    window.click("Cancel");
                }

                assert!(matches!(window.app.dialogs.as_slice(), [Dialog::Connection(form)] if form.is_dirty()));
                assert_eq!((&window.app.connections[0], changed_rows(&window)), (&before, 1));
                assert_eq!(window.app.tabs[0].session, session);
                assert!(!window.app.tabs[0].connection_changed());
                window.wait();
            }

            window.click("Save");
            window.wait();
            window.click("Discard and save");
            assert!(window.app.dialogs.is_empty());
            assert_ne!(window.app.connections[0], before);
            assert_eq!(changed_rows(&window), 0);
            assert!(window.app.tabs[0].connection_changed());
        }
    }

    #[test]
    fn a_new_name_or_color_keeps_changes_and_sessions() {
        let mut window = form_over_an_edit(|c| {
            c.name = "Zoë's shop".into();
            c.color = Some([1, 2, 3]);
            c.env = EnvTag::Staging;
            c.probe_port = true;
            c.probe_hint = "Start the tunnel".into();
        });
        let session = window.app.tabs[0].session;
        window.click("Save");
        assert!(window.app.dialogs.is_empty());
        assert_eq!(window.app.connections[0].name, "Zoë's shop");
        assert_eq!((window.app.tabs[0].session, changed_rows(&window)), (session, 1));
        assert!(session.is_some() && !window.app.tabs[0].connection_changed());

        while let Ok(command) = window.commands.try_recv() {
            assert!(!matches!(command, Command::Close { .. } | Command::Open { .. }));
        }
    }

    #[test]
    fn every_other_setting_needs_a_new_session() {
        let connection = Connection::default();
        let changes: [fn(&mut Connection); 9] = [
            |c| c.id.push('x'),
            |c| c.engine = Engine::MySql,
            |c| c.host.push('x'),
            |c| c.port += 1,
            |c| c.database.push('x'),
            |c| c.user.push('x'),
            |c| c.tls.trust_server_cert = !c.tls.trust_server_cert,
            |c| c.read_only = !c.read_only,
            |c| c.enabled = !c.enabled,
        ];
        assert!(connection.same_session(&connection.clone()));

        for change in changes {
            let mut other = connection.clone();
            change(&mut other);
            assert!(!connection.same_session(&other), "{other:?}");
        }
    }

    #[test]
    fn a_connection_waits_for_changes_that_are_being_applied() {
        let mut window = form_over_an_edit(|c| c.read_only = true);
        let tab = window.app.tabs[0].id;
        window.app.apply_edits(tab, Vec::new());
        window.wait();
        window.click("Save");
        assert!(window.shows(APPLYING));
        assert!(!window.app.connections[0].read_only);
        assert_eq!(changed_rows(&window), 1);

        // Deleting it waits too.
        let id = window.app.connections[0].id.clone();
        window.app.dialogs = vec![Dialog::DeleteConnection {
            id,
            name: "Test".into(),
        }];
        window.wait();
        assert!(window.shows("Edited but not applied, will be lost: users (1)"));
        window.click("Delete");
        assert_eq!((window.app.dialogs.len(), window.app.connections.len()), (1, 1));
        assert_eq!(window.app.toasts.last(), Some(APPLYING));
    }

    #[test]
    fn a_table_of_a_deleted_connection_says_so() {
        let mut window = Window::new("SELECT 1");
        let id = window.app.connections[0].id.clone();
        window.app.connections.clear();
        window.app.forget_sessions(&id);
        assert_eq!(
            window.app.tabs[0].edit_note.as_deref(),
            Some("The connection was deleted")
        );
    }

    #[test]
    fn saved_hint_is_used_without_a_port_probe() {
        let connection = Connection {
            host: "database.example".into(),
            probe_hint: "  Start the développement tunnel\nthen reconnect.  ".into(),
            ..Connection::default()
        };
        assert_eq!(
            recovery_hint(&connection, &refused_connection()),
            Some(RecoveryHint::Saved(&connection.probe_hint))
        );

        for error in [
            DbError::new("Password authentication failed"),
            DbError::new("Timed out connecting to server"),
            DbError::new("Invalid SQL syntax"),
            DbError::lost("Connection reset while reading results"),
        ] {
            assert_eq!(recovery_hint(&connection, &error), None);
        }
    }

    #[test]
    fn blank_hints_use_the_fallback_only_for_loopback() {
        for host in [
            "localhost",
            "LOCALHOST.",
            "127.2.3.4",
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
        ] {
            let connection = Connection {
                host: host.into(),
                probe_hint: " \t".into(),
                ..Connection::default()
            };
            assert_eq!(
                recovery_hint(&connection, &refused_connection()),
                Some(RecoveryHint::Loopback),
                "{host}"
            );
        }

        let connection = Connection {
            host: "192.0.2.1".into(),
            ..Connection::default()
        };
        assert_eq!(recovery_hint(&connection, &refused_connection()), None);
    }

    #[test]
    fn long_hints_fit_in_a_narrow_failure_panel() {
        let connection = Connection {
            probe_hint: "é".repeat(4_000),
            ..Connection::default()
        };
        let palette = Palette::for_dark(true);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(180.0, 200.0))),
            ..Default::default()
        };
        let mut output = egui::Context::default().run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let panel = ui.max_rect();
                connection_failure(ui, &palette, Some(&connection), &refused_connection());
                assert!(panel.contains_rect(ui.min_rect()));
            });
        });
        output.textures_delta.clear();
    }
}
