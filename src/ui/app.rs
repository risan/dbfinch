//! App state, worker events and the actions the screens call.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use crate::config::{self, APP_NAME, AppDirs, Connection, Engine, EnvTag, SavedState, SavedTab, Settings, ThemeChoice};
use crate::csv_file::{self, Progress};
use crate::db::{
    ColumnInfo, ConnectRequest, DbError, DbObject, ExecEvent, ExecOptions, Exported, ForeignKey, OPEN_TRANSACTION,
    ObjectKind, Routine, RoutineKind, ScriptOf, ServerInfo, TableDetail,
};
use crate::editsql::{EditTarget, TableView};
use crate::guard;
use crate::history::History;
use crate::plan::Plan;
use crate::result::{BYTE_BUDGET, Capped, ColKind, ResultTable};
use crate::secrets;
use crate::sqlfile;
use crate::sqltext;
use crate::theme::Palette;
use crate::update::Updater;
use crate::worker::{self, Command, Event, Probe, SessionId, TxAction, WorkerHandle};

use super::dialogs::Dialog;
use super::editor::{CompletionSource, EditorState, RunRequest};
use super::files::{Looking, Opening, Saving, TabFile};
use super::find_bar::FindBar;
use super::grid::{GridState, TableEdit};
use super::plan::PlanView;
use super::widgets::Toasts;
use super::window_place::WindowPlace;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxMode {
    Auto,
    Manual,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TabKind {
    Query,
    Table { schema: String, table: String },
}

pub struct ResultView {
    pub table: ResultTable,
    pub capped: Option<Capped>,
}

#[derive(Clone, Debug)]
pub struct RunSummary {
    pub rows: usize,
    pub capped: Option<Capped>,
    pub elapsed: Duration,
    pub affected: Option<u64>,
    /// The run was cancelled or failed, so its last result may lack rows.
    pub interrupted: bool,
}

pub enum SessionState {
    Closed,
    Opening { since: Instant },
    Ready,
    Failed(DbError),
}

pub struct Running {
    pub run_id: u64,
    pub started: Instant,
    pub sql: String,
    /// Set when the rows go to a file and the loaded ones stay.
    pub export: Option<Exporting>,
    /// Set when only the plan was asked for, to the first line of the
    /// statement in the editor.
    pub plan: Option<u32>,
}

pub struct Exporting {
    pub file: String,
    pub progress: Progress,
    /// Where the query starts in the editor, when it was run from there.
    first_line: Option<u32>,
    /// What the user must know about the finished file.
    note: Option<&'static str>,
}

/// What waits for the session to open.
pub enum Pending {
    Query {
        sql: String,
        /// Its first line in the editor.
        first_line: u32,
        /// The user agreed to run it, whatever it does.
        asked: bool,
    },
    Export(ExportJob),
    /// Only its plan.
    Plan {
        sql: String,
        first_line: u32,
    },
}

pub struct ExportJob {
    pub sql: String,
    pub target: PathBuf,
    /// Refuse on any other connection than this one.
    pub connection: Option<u64>,
    pub first_line: Option<u32>,
    pub note: Option<&'static str>,
}

impl ExportJob {
    fn exporting(&self) -> Exporting {
        Exporting {
            file: super::file_name(&self.target),
            progress: Progress::default(),
            first_line: self.first_line,
            note: self.note,
        }
    }
}

/// How the loaded rows were read, to read all of them again.
pub struct ResultSource {
    pub run_id: u64,
    session: SessionId,
    pub sql: String,
    connection: Option<u64>,
    /// A table tab names its table, so any connection of its session will do.
    table: bool,
    /// The name can mean another table: see `guard::may_move_names`.
    moved: bool,
    note: Option<&'static str>,
    /// Why this query cannot be saved to a file.
    pub(super) refused: Option<String>,
}

const OWN_LIMIT: &str = "The query of this tab was changed, so the file has the rows of that query. If it has a limit \
                         of its own, the limit was kept.";
pub(super) const APPLYING: &str = "Wait until your changes are applied.";
pub(super) const APPLY_STOPPED: &str = "Stopped. Nothing was saved, and your changes are still here.";
const CHANGED: &str = "The connection was closed or changed. Run the query again first.";
/// A new session can lead to another server, which may have a row with the same key.
pub(super) const OLD_ROWS: &str =
    "The connection was changed after these rows were loaded. Nothing was applied. Revert, then run the table again.";
const TOO_LONG_FOR_EXCEL: &str = "Excel opens only the first 1,048,576 lines of a file, so it does not show all rows.";
const EXCEL_ROWS: u64 = 1_048_575;

pub struct Tab {
    pub id: u64,
    pub title: String,
    pub kind: TabKind,
    pub connection: String,
    pub database: String,
    pub editor: EditorState,
    pub session: Option<SessionId>,
    pub session_state: SessionState,
    /// What to run once the session is open.
    pub pending: Option<Pending>,
    pub running: Option<Running>,
    pub run_first_line: u32,
    /// The SQL of the last run, for "Run again" and the re-run after Apply.
    pub last_sql: String,
    /// The table the last run read from, for "Copy as INSERT".
    pub source_table: Option<String>,
    pub results: Vec<ResultView>,
    pub source: Option<ResultSource>,
    /// The last file with all rows, for the status bar.
    pub exported: Option<String>,
    pub messages: Vec<String>,
    pub error: Option<DbError>,
    pub plan: Option<PlanView>,
    pub active_result: usize,
    pub tx_mode: TxMode,
    pub in_transaction: bool,
    pub summary: Option<RunSummary>,
    pub evicted: bool,
    pub last_viewed: u64,
    pub grid: GridState,
    pub edit: Option<TableEdit>,
    pub edit_note: Option<String>,
    pub view: TableView,
    /// The filter this tab was opened with, when it follows a foreign key.
    pub jump: Option<String>,
    /// The query made from `view`; filters are offered while it is unchanged.
    pub view_sql: String,
    /// The row limit of the last run, when that run was the query made from `view`.
    pub run_limit: Option<usize>,
    /// The full value fetched for the side panel: (row, col, text).
    pub full_value: Option<(usize, usize, String)>,
    pub show_value_panel: bool,
    /// The value panel's last text and how it is shown (indented JSON).
    pub shown_value: (String, String),
    pub close_after_transaction: bool,
    pub close_after_export: bool,
    /// A session that was busy when its connection was edited. It still has
    /// the old settings, so it is not used again once it is free.
    old_session: Option<SessionId>,
    /// A session in which this tab may have run `USE` or something like it.
    moved_session: Option<SessionId>,
    /// The `.sql` file of a query tab.
    pub file: Option<TabFile>,
    pub saving: Option<Saving>,
}

impl Tab {
    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    pub fn exporting(&self) -> Option<&Exporting> {
        self.running.as_ref()?.export.as_ref()
    }

    /// A run that replaces the loaded rows.
    pub fn is_loading(&self) -> bool {
        self.is_running() && self.exporting().is_none() && !self.is_planning()
    }

    /// Asking for a plan. Nothing runs and the loaded rows stay.
    pub fn is_planning(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.plan.is_some())
    }

    /// Keeps the text of an open cell as a change, before something hides it.
    pub fn finish_cell(&mut self) {
        if let Some(result) = self.results.get(self.active_result) {
            self.grid.finish_edit(&result.table, self.edit.as_mut());
        }
    }

    /// Shows the error of a run or a connection, and not the plan.
    fn fail(&mut self, error: DbError) {
        self.error = Some(error);

        if let Some(plan) = &mut self.plan {
            plan.shown = false;
        }
    }

    /// Still opening its session: no query has reached the server yet.
    pub fn is_connecting(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.run_id == 0)
    }

    /// The table tab still runs the query made from its view.
    pub fn view_unchanged(&self) -> bool {
        !self.view_sql.is_empty() && self.editor.text == self.view_sql && self.last_sql == self.view_sql
    }

    /// A table tab whose view has this one filter, without an order or a changed
    /// query.
    fn views_only(&self, filter: &str) -> bool {
        self.view.filters == [filter] && self.view.sort.is_none() && self.editor.text == self.view_sql
    }

    /// The rows of the present view are here or on their way.
    fn has_rows_of_view(&self) -> bool {
        let failed = self.error.is_some() || self.summary.as_ref().is_some_and(|s| s.interrupted);
        self.is_connecting()
            || (self.last_sql == self.view_sql && !failed && !self.evicted && !self.connection_changed())
    }

    /// The connection was edited after the last run, so the rows may be from
    /// another server than the one it names now.
    pub fn connection_changed(&self) -> bool {
        self.source.as_ref().and_then(|s| s.refused.as_deref()) == Some(CHANGED)
    }

    /// It, or the rows it shows, may be from another table of the same name.
    fn has_moved(&self) -> bool {
        (self.moved_session.is_some() && self.moved_session == self.session)
            || self.source.as_ref().is_some_and(|source| source.moved)
    }

    /// Opened to show the row of a foreign key, and still does.
    fn is_jump(&self) -> bool {
        self.jump
            .as_ref()
            .is_some_and(|filter| self.view.filters.contains(filter))
    }

    /// Cell edits not sent to the server yet.
    pub fn pending_edits(&self) -> usize {
        self.edit.as_ref().map_or(0, TableEdit::pending)
    }

    pub fn result_bytes(&self) -> usize {
        let rows: usize = self.results.iter().map(|r| r.table.bytes()).sum();
        rows + self.plan.as_ref().map_or(0, PlanView::bytes)
    }

    /// What a file made from this result would lack, one sentence per reason.
    /// Empty when the result holds everything the query returned.
    pub fn missing_from_result(&self, index: usize) -> Vec<String> {
        let Some(result) = self.results.get(index) else {
            return Vec::new();
        };
        let mut missing = Vec::new();
        let rows = result.table.row_count();
        let last = index + 1 == self.results.len();

        if last && self.is_loading() {
            missing.push("The query is still running, so more rows may arrive.".to_owned());
        } else if last && self.summary.as_ref().is_some_and(|s| s.interrupted) {
            missing.push("The query was stopped before it finished, so rows may be missing.".to_owned());
        }

        match result.capped {
            Some(Capped::RowCap(n)) => missing.push(format!(
                "The query was stopped at the limit of {} rows. The rows after that are missing.",
                super::format_number(n)
            )),
            Some(Capped::ByteBudget) => missing
                .push("The query was stopped at the 40 MB memory limit. The rows after that are missing.".to_owned()),
            None if index == 0 && self.run_limit == Some(rows) => missing.push(format!(
                "This tab reads the first {} rows. The table may have more.",
                super::format_number(rows)
            )),
            None => {}
        }

        match result.table.shortened_cells() {
            0 => {}
            n => missing.push(format!(
                "{} long value{} shortened. DBFinch keeps the first 4 KB of text and 32 bytes of binary data.",
                super::format_number(n),
                if n == 1 { " is" } else { "s are" }
            )),
        }

        missing
    }
}

/// Schema objects for one schema, loaded on demand.
#[derive(Default)]
pub struct SchemaNode {
    pub name: String,
    pub expanded: bool,
    pub objects: Option<Vec<DbObject>>,
    /// Columns by table name, in table order.
    pub columns: Option<HashMap<String, Vec<ColumnInfo>>>,
    pub expanded_tables: HashSet<String>,
    /// The groups that are open under a table.
    pub open_groups: HashSet<(String, Group)>,
    /// Separate from the tables, so an error here does not hide those.
    pub routines: Option<Loaded<Vec<Routine>>>,
    pub open_routines: HashSet<RoutineKind>,
    pub loading: bool,
    pub error: Option<String>,
}

/// What a table has in the tree besides its columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Group {
    Indexes,
    ForeignKeys,
}

/// A part of the tree that is read on its own.
#[derive(Debug)]
pub enum Loaded<T> {
    /// Asked by this session. Once it is closed, the answer never comes.
    Loading(SessionId),
    Ready(T),
    Failed(String),
}

impl<T> Loaded<T> {
    /// Whether to ask in this session. After an error only the user asks again.
    pub fn is_missing(state: Option<&Self>, session: SessionId) -> bool {
        match state {
            None => true,
            Some(Loaded::Loading(asked)) => *asked != session,
            Some(_) => false,
        }
    }

    fn answered(result: Result<T, DbError>) -> Self {
        match result {
            Ok(found) => Loaded::Ready(found),
            Err(error) => Loaded::Failed(error.message),
        }
    }
}

/// The indexes and foreign keys of one table.
pub type Detail = Loaded<TableDetail>;

#[derive(Default)]
pub struct SchemaCache {
    pub databases: Vec<String>,
    pub databases_error: Option<String>,
    pub schemas: Vec<SchemaNode>,
    pub loaded: bool,
    pub error: Option<String>,
    /// By schema and table.
    pub details: HashMap<(String, String), Detail>,
    /// Built on first use and dropped when the schema data changes.
    completion: Option<Arc<CompletionSource>>,
}

impl SchemaCache {
    pub fn schema_mut(&mut self, name: &str) -> Option<&mut SchemaNode> {
        self.completion = None;
        self.schemas.iter_mut().find(|s| s.name == name)
    }

    /// The node for a schema, also before the schema list has arrived.
    fn schema_or_new(&mut self, name: &str) -> &mut SchemaNode {
        self.completion = None;
        let index = self.schemas.iter().position(|s| s.name == name).unwrap_or_else(|| {
            self.schemas.push(SchemaNode {
                name: name.to_owned(),
                ..Default::default()
            });
            self.schemas.len() - 1
        });
        &mut self.schemas[index]
    }

    pub fn columns_of(&self, schema: &str, table: &str) -> Option<&[ColumnInfo]> {
        let node = self.schemas.iter().find(|s| s.name == schema)?;
        let columns = node.columns.as_ref()?;
        Some(columns.get(table).map(Vec::as_slice).unwrap_or(&[]))
    }

    /// Empty while they are not known.
    pub fn foreign_keys_of(&self, schema: &str, table: &str) -> &[ForeignKey] {
        match self.details.get(&(schema.to_owned(), table.to_owned())) {
            Some(Detail::Ready(detail)) => &detail.foreign_keys,
            _ => &[],
        }
    }

    fn is_view(&self, schema: &str, name: &str) -> bool {
        self.schemas
            .iter()
            .find(|s| s.name == schema)
            .and_then(|s| s.objects.as_ref())
            .and_then(|objects| objects.iter().find(|o| o.name == name))
            .is_some_and(|o| o.kind == ObjectKind::View)
    }

    pub fn completion(&mut self) -> Arc<CompletionSource> {
        if self.completion.is_none() {
            self.completion = Some(Arc::new(self.build_completion()));
        }

        self.completion.clone().unwrap_or_default()
    }

    fn build_completion(&self) -> CompletionSource {
        let mut source = CompletionSource {
            schemas: self.schemas.iter().map(|s| s.name.clone()).collect(),
            ..Default::default()
        };

        for schema in &self.schemas {
            if let Some(objects) = &schema.objects {
                source
                    .tables
                    .extend(objects.iter().map(|o| (schema.name.clone(), o.name.clone())));
            }

            for (table, columns) in schema.columns.iter().flatten() {
                source
                    .columns
                    .entry(table.to_lowercase())
                    .or_default()
                    .extend(columns.iter().map(|c| c.name.clone()));
            }
        }

        source
    }
}

/// Groups a schema's columns by table, keeping their order.
fn by_table(columns: Vec<ColumnInfo>) -> HashMap<String, Vec<ColumnInfo>> {
    let mut map: HashMap<String, Vec<ColumnInfo>> = HashMap::new();

    for column in columns {
        map.entry(column.table.clone()).or_default().push(column);
    }

    map
}

const LOADING_COLUMNS: &str = "Loading columns…";

/// Tree sessions kept open after switching away, so switching back is instant.
const PARKED_METAS: usize = 3;

/// The tree's connection: one session per current connection and database.
pub struct Meta {
    pub session: SessionId,
    pub connection: String,
    pub database: String,
    pub state: SessionState,
    pub info: Option<ServerInfo>,
}

pub struct TestState {
    pub result: Option<Result<ServerInfo, DbError>>,
}

/// A CREATE script that was asked for.
pub struct ScriptRequest {
    session: SessionId,
    connection: String,
    database: String,
    schema: String,
    object: ScriptOf,
    /// In a new tab. Otherwise it is copied.
    open: bool,
    asked: Instant,
    /// The user knows that it takes long.
    told: bool,
}

impl ScriptRequest {
    fn is_same(&self, other: &Self) -> bool {
        self.session == other.session
            && self.schema == other.schema
            && self.object == other.object
            && self.open == other.open
    }
}

/// A CSV file that is being written.
pub struct Save {
    pub file: String,
    pub kind: SaveKind,
}

pub enum SaveKind {
    Csv {
        rows: usize,
        result: Receiver<csv_file::Saved>,
    },
    /// The text of a tab, to its `.sql` file.
    Tab { id: u64, result: Receiver<sqlfile::Saved> },
}

/// What the user was asked already about a tab that closes. Each answer covers
/// the questions before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Answered {
    Nothing,
    /// Drop the changed rows.
    Edits,
    /// Drop the text that is not in the file.
    File,
}

pub struct App {
    pub dirs: AppDirs,
    pub settings: Settings,
    pub connections: Vec<Connection>,
    pub worker: WorkerHandle,
    pub palette: Palette,
    next_id: u64,
    view_clock: u64,
    pub current: Option<String>,
    pub meta: Option<Meta>,
    /// Ready tree sessions of recently used connections, oldest first.
    parked: Vec<Meta>,
    pub caches: HashMap<(String, String), SchemaCache>,
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub probes: HashMap<String, bool>,
    pub toasts: Toasts,
    pub dialogs: Vec<Dialog>,
    pub tests: HashMap<u64, TestState>,
    pub history: History,
    pub tree_filter: String,
    pub title: String,
    pub allow_close: bool,
    pub dark_title_bar: Option<bool>,
    pub value_requests: HashMap<u64, (u64, usize, usize)>,
    pub apply_runs: HashMap<u64, u64>,
    pub scripts: HashMap<u64, ScriptRequest>,
    /// Goes to the clipboard with the next frame.
    pub to_copy: Option<String>,
    pub updater: Updater,
    pub saves: Vec<Save>,
    pub find: FindBar,
    /// The height of the results before the find bar took some of it: in query
    /// tabs and in table tabs.
    pub results_height: [Option<f32>; 2],
    pub results_limited: [bool; 2],
    pub window_place: WindowPlace,
    pub opening: Vec<Opening>,
    pub looking: Looking,
    /// The user quits although some text cannot be stored.
    pub lose_text: bool,
    pub repaint: Arc<dyn Fn() + Send + Sync>,
}

impl App {
    pub fn new(ctx: &egui::Context, dirs: AppDirs) -> Self {
        dirs.ensure();
        let settings = config::load_settings(&dirs);
        let mut toasts = Toasts::default();
        let connections = match config::load_connections(&dirs) {
            Ok(connections) => connections,
            Err(error) => {
                toasts.show(error);
                Vec::new()
            }
        };
        for connection in &connections {
            if let Err(error) = secrets::migrate_password(&connection.id, &connection.user) {
                toasts.show(format!(
                    "Could not move the saved password for {}: {error}",
                    connection.name
                ));
            }
        }
        let repaint_ctx = ctx.clone();
        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(move || repaint_ctx.request_repaint());
        let worker = worker::start(repaint.clone());
        let updater = Updater::new(dirs.clone(), repaint.clone());
        let history = History::new(dirs.clone());

        let mut app = Self {
            dirs,
            settings,
            connections,
            worker,
            palette: Palette::dark(),
            next_id: 1,
            view_clock: 0,
            current: None,
            meta: None,
            parked: Vec::new(),
            caches: HashMap::new(),
            tabs: Vec::new(),
            active: 0,
            probes: HashMap::new(),
            toasts,
            dialogs: Vec::new(),
            tests: HashMap::new(),
            history,
            tree_filter: String::new(),
            title: String::new(),
            allow_close: false,
            dark_title_bar: None,
            value_requests: HashMap::new(),
            apply_runs: HashMap::new(),
            scripts: HashMap::new(),
            to_copy: None,
            updater,
            saves: Vec::new(),
            find: FindBar::default(),
            results_height: [None; 2],
            results_limited: [false; 2],
            window_place: WindowPlace::default(),
            opening: Vec::new(),
            looking: Looking::default(),
            lose_text: false,
            repaint,
        };

        app.apply_theme_choice(ctx);
        app.update_probes();

        // Tabs first, so opening the last connection does not add an empty tab.
        app.restore_tabs();
        app.look_at_files();
        let restored = app
            .active_tab()
            .and_then(|t| app.connection(&t.connection))
            .is_some_and(|c| c.enabled);

        if restored {
            // The tree follows the restored tab; its connection stays as saved.
            app.activate(app.active);
        } else if let Some(id) = app
            .settings
            .last_connection
            .clone()
            .filter(|id| app.connection(id).is_some_and(|c| c.enabled))
        {
            app.select_connection(&id);
        }

        app
    }

    pub fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn connection(&self, id: &str) -> Option<&Connection> {
        self.connections.iter().find(|c| c.id == id)
    }

    pub fn current_connection(&self) -> Option<&Connection> {
        self.current.as_deref().and_then(|id| self.connection(id))
    }

    pub fn current_database(&self) -> Option<String> {
        self.meta.as_ref().map(|m| m.database.clone())
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    pub fn cache(&self) -> Option<&SchemaCache> {
        let meta = self.meta.as_ref()?;
        self.caches.get(&(meta.connection.clone(), meta.database.clone()))
    }

    pub fn cache_mut(&mut self) -> Option<&mut SchemaCache> {
        let key = {
            let meta = self.meta.as_ref()?;
            (meta.connection.clone(), meta.database.clone())
        };
        self.caches.get_mut(&key)
    }

    pub fn cache_for(&self, connection: &str, database: &str) -> Option<&SchemaCache> {
        self.caches.get(&(connection.to_owned(), database.to_owned()))
    }

    pub fn apply_theme_choice(&mut self, ctx: &egui::Context) {
        let preference = match self.settings.theme {
            ThemeChoice::System => egui::ThemePreference::System,
            ThemeChoice::Light => egui::ThemePreference::Light,
            ThemeChoice::Dark => egui::ThemePreference::Dark,
        };
        ctx.set_theme(preference);
        ctx.set_zoom_factor(f32::from(self.settings.text_scale) / 100.0);
    }

    pub fn save_settings(&self) {
        let _ = config::save_settings(&self.dirs, &self.settings);
    }

    pub fn save_connections(&mut self) {
        if let Err(error) = config::save_connections(&self.dirs, &self.connections) {
            self.toasts.show(format!("Could not save connections: {error}"));
        }

        self.update_probes();
    }

    pub fn add_connection(&mut self) {
        let form = super::connections::ConnectionForm::new_connection();
        self.dialogs.push(Dialog::Connection(Box::new(form)));
    }

    pub fn update_probes(&self) {
        let probes = self
            .connections
            .iter()
            .filter(|c| c.probe_port && !c.host.is_empty())
            .map(|c| Probe {
                key: c.id.clone(),
                host: c.host_name().to_owned(),
                port: c.port,
            })
            .collect();
        self.worker.send(Command::SetProbes(probes));
    }

    pub fn connect_request(&self, connection: &Connection, database: Option<String>) -> ConnectRequest {
        let password = secrets::load_password(&connection.id).ok().flatten();
        ConnectRequest {
            ca_path: connection.ca_path(&self.dirs),
            connection: connection.clone(),
            password,
            database,
            timeout: crate::db::CONNECT_TIMEOUT,
        }
    }

    // ----- Connection and tree -----

    pub fn select_connection(&mut self, id: &str) {
        let Some(connection) = self.connection(id).cloned() else {
            return;
        };

        if !connection.enabled {
            self.toasts.show(format!("{} is disabled.", connection.name));
            return;
        }

        // Come back to the database last used on this connection.
        let database = match &self.meta {
            Some(meta) if meta.connection == id => meta.database.clone(),
            _ if self.settings.last_connection.as_deref() == Some(id) => self
                .settings
                .last_database
                .clone()
                .unwrap_or_else(|| connection.database.clone()),
            _ => connection.database.clone(),
        };

        self.current = Some(id.to_owned());
        self.remember(id, &database);
        self.open_meta(&connection, database);

        // The active query tab follows the connection.
        let rebind = self
            .active_tab()
            .is_some_and(|t| t.kind == TabKind::Query && t.connection != id && !t.is_running() && !t.in_transaction);

        if rebind {
            let database = self.current_database().unwrap_or_default();
            self.rebind_active_tab(id.to_owned(), database);
        }

        if self.tabs.is_empty() {
            self.new_query_tab(String::new());
        }
    }

    fn remember(&mut self, connection: &str, database: &str) {
        let same = self.settings.last_connection.as_deref() == Some(connection)
            && self.settings.last_database.as_deref() == Some(database);

        if !same {
            self.settings.last_connection = Some(connection.to_owned());
            self.settings.last_database = Some(database.to_owned());
            self.save_settings();
        }
    }

    pub fn open_meta(&mut self, connection: &Connection, database: String) {
        if let Some(old) = self.meta.take() {
            self.park(old);
        }

        if let Some(index) = self
            .parked
            .iter()
            .position(|m| m.connection == connection.id && m.database == database)
        {
            self.meta = Some(self.parked.remove(index));
            self.load_visible_schemas();
            return;
        }

        let session = self.next_id();
        let request = self.connect_request(connection, Some(database.clone()).filter(|d| !d.is_empty()));
        self.worker.send(Command::Open { session, request });
        self.meta = Some(Meta {
            session,
            connection: connection.id.clone(),
            database: database.clone(),
            state: SessionState::Opening { since: Instant::now() },
            info: None,
        });
        self.caches.entry((connection.id.clone(), database)).or_default();
    }

    fn park(&mut self, meta: Meta) {
        if !matches!(meta.state, SessionState::Ready) {
            self.close_tree_session(meta.session);
            return;
        }

        self.parked.push(meta);

        if self.parked.len() > PARKED_METAS {
            let oldest = self.parked.remove(0);
            self.close_tree_session(oldest.session);
        }
    }

    /// The tabs of a connection with changes that are not applied yet, such as
    /// "users (2), orders (1)". Empty when there are none.
    pub fn tabs_with_edits(&mut self, id: &str) -> String {
        let mut titles = Vec::new();

        for tab in self.tabs.iter_mut().filter(|t| t.connection == id) {
            tab.finish_cell();

            if tab.pending_edits() > 0 {
                titles.push(format!("{} ({})", tab.title, tab.pending_edits()));
            }
        }

        titles.join(", ")
    }

    pub fn discard_edits_of(&mut self, id: &str) {
        for tab in self.tabs.iter_mut().filter(|t| t.connection == id) {
            tab.finish_cell();

            if let Some(edit) = &mut tab.edit {
                edit.clear();
            }
        }
    }

    /// Whether the server is still working on changes from a tab of this connection.
    pub fn is_applying_for(&self, id: &str) -> bool {
        self.tabs.iter().any(|t| t.connection == id && self.is_applying(t.id))
    }

    /// Closes every session of a connection that is not busy, so the next use
    /// opens one with its new settings. Called after an edit or a delete.
    pub fn forget_sessions(&mut self, id: &str) {
        let mut closed = Vec::new();
        let mut waiting = Vec::new();

        if self.meta.as_ref().is_some_and(|m| m.connection == id) {
            closed.extend(self.meta.take().map(|m| m.session));
        }

        self.parked.retain(|m| {
            if m.connection == id {
                closed.push(m.session);
                false
            } else {
                true
            }
        });

        let deleted = self.connection(id).is_none();
        let read_only = self.connection(id).is_none_or(|c| c.read_only);

        for tab in self.tabs.iter_mut().filter(|t| t.connection == id) {
            // Its rows may be from another server than the one named now.
            if let Some(source) = &mut tab.source {
                source.refused = Some(CHANGED.into());
            }

            tab.plan = None;

            if read_only {
                tab.tx_mode = TxMode::Auto;

                if tab.edit.take().is_some() {
                    let note = if deleted {
                        "The connection was deleted"
                    } else {
                        "Read-only connection"
                    };
                    tab.edit_note = Some(note.into());
                }
            }

            // Its session opens with the old settings. Nothing ran there yet.
            if tab.is_connecting() {
                tab.running = None;
                waiting.extend(tab.pending.take().map(|work| (tab.id, work)));
            }

            if tab.is_running() || tab.in_transaction {
                tab.old_session = tab.session;
                continue;
            }

            if let Some(session) = tab.session.take() {
                closed.push(session);
            }

            tab.session_state = SessionState::Closed;
        }

        for session in closed {
            self.close_tree_session(session);
        }

        self.caches.retain(|(connection, _), _| connection != id);
        self.probes.remove(id);

        // Does nothing when the connection was deleted.
        for (tab, work) in waiting {
            self.start(tab, work);
        }
    }

    /// The tree cache a tree session (current or parked) fills.
    fn cache_of_session(&mut self, session: SessionId) -> Option<&mut SchemaCache> {
        let meta = self
            .meta
            .iter()
            .chain(self.parked.iter())
            .find(|m| m.session == session)?;
        let key = (meta.connection.clone(), meta.database.clone());
        self.caches.get_mut(&key)
    }

    pub fn select_database(&mut self, database: String) {
        let Some(connection) = self.current_connection().cloned() else {
            return;
        };

        self.remember(&connection.id, &database);
        self.open_meta(&connection, database.clone());

        let rebind = self
            .active_tab()
            .is_some_and(|t| t.kind == TabKind::Query && !t.is_running() && !t.in_transaction);

        if rebind {
            self.rebind_active_tab(connection.id.clone(), database);
        }
    }

    pub fn refresh_tree(&mut self) {
        let Some(meta) = &self.meta else {
            return;
        };
        let session = meta.session;
        let key = (meta.connection.clone(), meta.database.clone());
        let cache = self.caches.entry(key).or_default();
        // What is open stays open. The tree asks for the details of the open
        // tables when it draws them.
        cache.schemas = std::mem::take(cache)
            .schemas
            .into_iter()
            .filter(|s| s.expanded)
            .map(|s| SchemaNode {
                name: s.name,
                expanded: true,
                expanded_tables: s.expanded_tables,
                open_groups: s.open_groups,
                open_routines: s.open_routines,
                loading: true,
                ..Default::default()
            })
            .collect();
        let expanded: Vec<String> = cache.schemas.iter().map(|s| s.name.clone()).collect();
        self.worker.send(Command::LoadDatabases { session });
        self.worker.send(Command::LoadSchemas { session });

        for name in expanded {
            self.worker.send(Command::LoadObjects {
                session,
                schema: name.clone(),
            });
            self.worker.send(Command::LoadColumns { session, schema: name });
        }

        self.load_details_for(self.active);
    }

    /// Asks for the indexes and foreign keys of a table, unless they are known
    /// or on their way. After an error it asks again.
    pub fn load_detail(&mut self, schema: &str, table: &str) {
        if let Some(session) = self.meta.as_ref().map(|m| m.session) {
            self.load_detail_in(session, schema, table);
        }
    }

    fn load_detail_in(&mut self, session: SessionId, schema: &str, table: &str) {
        let Some(cache) = self.cache_of_session(session) else {
            return;
        };
        let key = (schema.to_owned(), table.to_owned());

        let state = cache.details.get(&key);

        if !Detail::is_missing(state, session) && !matches!(state, Some(Detail::Failed(_))) {
            return;
        }

        cache.details.insert(key, Detail::Loading(session));
        self.worker.send(Command::LoadDetail {
            session,
            schema: schema.to_owned(),
            table: table.to_owned(),
        });
    }

    /// Asks for the procedures and functions of a schema, also after an error.
    pub fn load_routines(&mut self, schema: &str) {
        let Some(session) = self.meta.as_ref().map(|m| m.session) else {
            return;
        };

        if let Some(node) = self.cache_mut().and_then(|c| c.schema_mut(schema)) {
            node.routines = Some(Loaded::Loading(session));
            self.worker.send(Command::LoadRoutines {
                session,
                schema: schema.to_owned(),
            });
        }
    }

    /// Reads the CREATE script of an object, to copy it or to open it in a tab.
    pub fn request_script(&mut self, schema: &str, object: ScriptOf, open: bool) {
        let Some(meta) = &self.meta else {
            return;
        };
        // The script names a MySQL table without its database.
        let mysql = self
            .connection(&meta.connection)
            .is_some_and(|c| c.engine == Engine::MySql);
        let own = !mysql || self.is_only_schema(&meta.connection, &meta.database, schema);
        let database = if own { meta.database.as_str() } else { schema };
        let request = ScriptRequest {
            session: meta.session,
            connection: meta.connection.clone(),
            database: database.to_owned(),
            schema: schema.to_owned(),
            object,
            open,
            asked: Instant::now(),
            told: false,
        };

        // A second click while it loads.
        if self.scripts.values().any(|r| r.is_same(&request)) {
            return;
        }

        let request_id = self.next_id();
        self.worker.send(Command::LoadScript {
            session: request.session,
            request_id,
            schema: request.schema.clone(),
            object: request.object.clone(),
        });
        self.scripts.insert(request_id, request);
    }

    fn on_script(&mut self, request_id: u64, result: Result<String, DbError>) {
        // Gone when its session was closed, which the user knows.
        let Some(request) = self.scripts.remove(&request_id) else {
            return;
        };
        let name = request.object.name();

        match result {
            Err(error) => self
                .toasts
                .show(format!("No CREATE script of {name}: {}", error.message)),
            Ok(script) if request.open => {
                let id = self.next_id();
                let title = name.to_owned();
                self.tabs.push(new_tab(
                    id,
                    title,
                    TabKind::Query,
                    request.connection,
                    request.database,
                    script,
                ));
                self.activate(self.tabs.len() - 1);
                self.save_state();
            }
            Ok(script) => {
                self.toasts.show(format!("Copied the CREATE script of {name}"));
                self.to_copy = Some(script);
            }
        }
    }

    /// Copies a script that has arrived, and says so when one takes long.
    pub(super) fn follow_scripts(&mut self, ctx: &egui::Context) {
        const QUIET: Duration = Duration::from_millis(300);

        if let Some(text) = self.to_copy.take() {
            ctx.copy_text(text);
        }

        for request in self.scripts.values_mut().filter(|r| !r.told) {
            match QUIET.checked_sub(request.asked.elapsed()) {
                Some(left) if !left.is_zero() => ctx.request_repaint_after(left),
                _ => {
                    request.told = true;
                    self.toasts.show("Reading the script…");
                }
            }
        }
    }

    /// Closes a session of the tree. What it was asked is not answered any more.
    fn close_tree_session(&mut self, session: SessionId) {
        self.worker.send(Command::Close { session });
        let waiting = self.scripts.len();
        self.scripts.retain(|_, request| request.session != session);

        if self.scripts.len() < waiting {
            self.toasts.show("The connection was closed before the script arrived");
        }
    }

    /// Loads the foreign keys that the rows of a table tab can follow. Never in
    /// the session of the tab, which can have a transaction open.
    fn load_details_for(&mut self, index: usize) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let TabKind::Table { schema, table } = &tab.kind else {
            return;
        };

        // A session that is not open would log in again for each question, also
        // after a failure.
        let tree = self.tree_of(tab).filter(|m| matches!(m.state, SessionState::Ready));

        if let Some(session) = tree.map(|m| m.session) {
            let (schema, table) = (schema.clone(), table.clone());
            self.load_detail_in(session, &schema, &table);
        }
    }

    /// The tree session for the connection and database of a tab.
    fn tree_of(&self, tab: &Tab) -> Option<&Meta> {
        self.meta
            .iter()
            .chain(&self.parked)
            .find(|m| m.connection == tab.connection && m.database == tab.database)
    }

    pub fn load_visible_schemas(&mut self) {
        let Some(cache) = self.cache() else {
            return;
        };
        let filtering = !self.tree_filter.is_empty();
        let waiting: Vec<String> = cache
            .schemas
            .iter()
            .filter(|schema| (schema.expanded || filtering) && schema.objects.is_none() && !schema.loading)
            .map(|schema| schema.name.clone())
            .collect();

        for name in waiting {
            self.load_schema(&name);
        }
    }

    pub fn load_schema(&mut self, schema: &str) {
        if let Some(session) = self.meta.as_ref().map(|m| m.session) {
            self.load_schema_in(session, schema);
        }
    }

    fn load_schema_in(&mut self, session: SessionId, schema: &str) {
        let Some(cache) = self.cache_of_session(session) else {
            return;
        };
        let node = cache.schema_or_new(schema);

        if node.loading || (node.objects.is_some() && node.columns.is_some()) {
            return;
        }

        node.loading = true;
        node.error = None;
        self.worker.send(Command::LoadObjects {
            session,
            schema: schema.to_owned(),
        });
        self.worker.send(Command::LoadColumns {
            session,
            schema: schema.to_owned(),
        });
    }

    /// Loads the columns a table tab needs for editing through the tree
    /// session of its own connection and database, which may not be the
    /// current one. Without such a session, activating the tab opens it.
    fn load_columns_for(&mut self, index: usize) {
        let tab = &self.tabs[index];
        let TabKind::Table { schema, .. } = &tab.kind else {
            return;
        };

        if tab.results.is_empty() || tab.edit.is_some() || tab.edit_note.as_deref() != Some(LOADING_COLUMNS) {
            return;
        }

        if let Some(session) = self.tree_of(tab).map(|m| m.session) {
            let schema = schema.clone();
            self.load_schema_in(session, &schema);
        }
    }

    pub fn reconnect_meta(&mut self) {
        if let Some(meta) = self.meta.as_mut() {
            meta.state = SessionState::Opening { since: Instant::now() };
            self.worker.send(Command::Reconnect { session: meta.session });
        }
    }

    // ----- Tabs -----

    pub fn new_query_tab(&mut self, sql: String) -> usize {
        let id = self.next_id();
        let connection = self.current.clone().unwrap_or_default();
        let database = self.current_database().unwrap_or_default();
        let title = (1..)
            .map(|n| format!("query {n}"))
            .find(|title| self.tabs.iter().all(|t| t.title != *title))
            .unwrap_or_default();
        self.tabs
            .push(new_tab(id, title, TabKind::Query, connection, database, sql));
        self.active = self.tabs.len() - 1;
        self.touch_active();
        self.save_state();
        self.active
    }

    pub fn close_tab(&mut self, index: usize, answered: Answered) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };

        tab.finish_cell();

        if tab.exporting().is_some() {
            self.dialogs.push(Dialog::StopExport { tab: tab.id });
            return;
        }

        if tab.in_transaction {
            self.dialogs.push(Dialog::CloseTab { tab: tab.id });
            return;
        }

        if tab.pending_edits() > 0 && answered < Answered::Edits {
            self.dialogs.push(Dialog::DiscardEdits {
                tab: tab.id,
                count: tab.pending_edits(),
            });
            return;
        }

        if answered < Answered::File && self.waits_or_asks(index) {
            return;
        }

        let tab = self.tabs.remove(index);
        self.release_tab(&tab);

        if index < self.active || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }

        // The tree follows the tab that is shown now.
        self.activate(self.active);
        self.save_state();
    }

    /// Lets go of what a removed tab had.
    pub(super) fn release_tab(&mut self, tab: &Tab) {
        if let Some(session) = tab.session {
            self.worker.send(Command::Close { session });
        }

        self.apply_runs.retain(|_, id| *id != tab.id);
        self.value_requests.retain(|_, (id, _, _)| *id != tab.id);
    }

    /// Stops the export of a tab, then closes the tab. The file must be gone
    /// first, and an open transaction is still asked about.
    pub fn stop_export_and_close(&mut self, tab_id: u64) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };

        if self.tabs[index].exporting().is_some() {
            self.tabs[index].close_after_export = true;
            self.cancel_tab(index);
        } else {
            self.close_tab(index, Answered::Nothing);
        }
    }

    /// Closes the other tabs, except those with work that would be lost.
    pub fn close_other_tabs(&mut self, id: u64) {
        self.tabs.iter_mut().for_each(Tab::finish_cell);
        let others: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.id != id && !t.in_transaction && !t.is_running() && t.pending_edits() == 0)
            .filter(|t| t.saving.is_none() && !t.has_unsaved_file())
            .map(|t| t.id)
            .collect();

        for other in others {
            if let Some(index) = self.tab_index(other) {
                self.close_tab(index, Answered::Nothing);
            }
        }

        if let Some(index) = self.tab_index(id) {
            self.activate(index);
        }
    }

    pub fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    pub fn activate(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }

        self.active = index;
        self.touch_active();

        // The tree follows the tab's connection and database.
        let (connection, database) = {
            let tab = &self.tabs[index];
            (tab.connection.clone(), tab.database.clone())
        };

        let differs = self
            .meta
            .as_ref()
            .is_none_or(|m| m.connection != connection || m.database != database);

        if differs && let Some(conn) = self.connection(&connection).cloned().filter(|c| c.enabled) {
            self.current = Some(connection.clone());
            self.remember(&connection, &database);
            self.open_meta(&conn, database);
        }

        self.load_columns_for(index);
        self.load_details_for(index);
    }

    fn touch_active(&mut self) {
        self.view_clock += 1;
        let clock = self.view_clock;

        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.last_viewed = clock;
        }
    }

    pub(super) fn rebind_active_tab(&mut self, connection: String, database: String) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };

        if let Some(session) = tab.session.take() {
            self.worker.send(Command::Close { session });
        }

        // Another server or database plans in another way.
        if (&tab.connection, &tab.database) != (&connection, &database) {
            tab.plan = None;
        }

        tab.connection = connection;
        tab.database = database;
        tab.session_state = SessionState::Closed;
        tab.in_transaction = false;
    }

    pub fn open_table(&mut self, schema: &str, table: &str) {
        let connection = self.current.clone().unwrap_or_default();
        let database = self.current_database().unwrap_or_default();
        self.show_table(connection, database, schema, table, None);
    }

    /// Follows a foreign key from a table tab: shows the rows of another table
    /// that match a condition, on the connection of that tab.
    pub fn open_table_where(&mut self, tab_id: u64, schema: &str, table: &str, condition: String) {
        let Some(tab) = self.tab_index(tab_id).map(|index| &self.tabs[index]) else {
            return;
        };
        let (connection, database) = (tab.connection.clone(), tab.database.clone());
        self.show_table(connection, database, schema, table, Some(condition));
    }

    fn show_table(
        &mut self,
        connection: String,
        database: String,
        schema: &str,
        table: &str,
        condition: Option<String>,
    ) {
        let Some(engine) = self.connection(&connection).map(|c| c.engine) else {
            return;
        };

        // Queries and edits name the table without its database there, so the
        // tab must be connected to the database that has the table.
        let database = match engine {
            Engine::MySql if !self.is_only_schema(&connection, &database, schema) => schema.to_owned(),
            _ => database,
        };
        let kind = TabKind::Table {
            schema: schema.to_owned(),
            table: table.to_owned(),
        };
        let find = |wanted: &dyn Fn(&Tab) -> bool| {
            self.tabs.iter().position(|t| {
                t.kind == kind && t.connection == connection && t.database == database && !t.has_moved() && wanted(t)
            })
        };
        let open = match &condition {
            Some(condition) => find(&|t| t.views_only(condition) && t.has_rows_of_view()),
            // A tab with one row of a jump is not the table.
            None => find(&|t| t.view.filters.is_empty()).or_else(|| find(&|t| !t.is_jump())),
        };

        if let Some(index) = open {
            self.activate(index);
            return;
        }

        let view = TableView {
            limit: self.settings.table_rows,
            filters: condition.iter().cloned().collect(),
            sort: None,
        };
        let sql = view.select(engine, &qualified_name(engine, schema, table));
        // It failed, was stopped, or shows the rows of another server.
        let again = condition.as_ref().and_then(|condition| {
            find(&|t| t.views_only(condition) && !t.is_running() && !t.in_transaction && t.pending_edits() == 0)
        });

        if let Some(index) = again {
            self.change_table_view(index, |own| *own = view);
            self.activate(index);
            return;
        }

        let id = self.next_id();
        let mut tab = new_tab(id, table.to_owned(), kind, connection, database, sql.clone());
        tab.view = view;
        tab.jump = condition;
        tab.view_sql.clone_from(&sql);
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.touch_active();
        self.run_sql(sql, 1, false);
        // The tree follows a tab on another database.
        self.activate(self.active);
        self.save_state();
    }

    /// Whether the tree of a MySQL database shows this one, under a name that
    /// differs only in case. The server can change the case of the name in the
    /// settings, and it is the same database then.
    fn is_only_schema(&self, connection: &str, database: &str, schema: &str) -> bool {
        let cache = self.caches.get(&(connection.to_owned(), database.to_owned()));
        let shown = cache.map_or(&[][..], |cache| &cache.schemas);
        database.eq_ignore_ascii_case(schema) && matches!(shown, [only] if only.name == schema)
    }

    /// The first rows of a table, for a query tab on the connection of the tree.
    pub fn select_sql(&self, schema: &str, table: &str, limit: usize) -> String {
        self.current_connection().map_or_else(String::new, |c| {
            let view = TableView {
                limit,
                ..Default::default()
            };
            let mut name = qualified_name(c.engine, schema, table);

            // The tree of a MySQL connection without a database shows them all.
            if c.engine == Engine::MySql && self.current_database().as_deref() != Some(schema) {
                name = format!("{}.{name}", c.engine.quote_ident(schema));
            }

            view.select(c.engine, &name)
        })
    }

    /// Runs a table tab again with changed filters or order.
    pub fn change_table_view(&mut self, index: usize, change: impl FnOnce(&mut TableView)) {
        let tab = &self.tabs[index];
        let TabKind::Table { schema, table } = &tab.kind else {
            return;
        };
        let Some(engine) = self.connection(&tab.connection).map(|c| c.engine) else {
            return;
        };

        let name = qualified_name(engine, schema, table);

        if tab.is_running() || self.refuse_with_pending_edits(index) {
            return;
        }

        let tab = &mut self.tabs[index];
        change(&mut tab.view);
        let sql = tab.view.select(engine, &name);
        tab.editor.set_text(sql.clone());
        tab.view_sql.clone_from(&sql);
        self.active = index;
        self.run_sql(sql, 1, false);
    }

    /// A new run replaces the rows that pending edits belong to.
    fn refuse_with_pending_edits(&mut self, index: usize) -> bool {
        // A click in the toolbar comes before the grid sees that it lost the focus.
        self.tabs[index].finish_cell();
        let pending = self.tabs[index].pending_edits() > 0;

        if pending {
            self.toasts.show("Apply or revert your changes first");
        }

        pending
    }

    // ----- Running -----

    /// Runs the selection or statement under the cursor, or the whole tab.
    pub fn run_request(&mut self, request: RunRequest) {
        if let Some((sql, first_line)) = self.requested_sql(request) {
            let chosen = |tab: &Tab| request == RunRequest::All || tab.editor.selection_bytes().is_some();
            let whole = self.active_tab().filter(|tab| !chosen(tab)).is_some_and(|tab| {
                self.connection(&tab.connection)
                    .is_some_and(|c| sqltext::is_long_module(c.engine, &sql))
            });

            if whole {
                self.toasts
                    .show("Everything up to the next GO belongs to it, so all of that runs");
            }

            self.run_sql(sql, first_line, true);
        }
    }

    /// The SQL to run in the active tab, and its first line in the editor.
    pub fn requested_sql(&mut self, request: RunRequest) -> Option<(String, u32)> {
        let tab = self.active_tab().filter(|tab| !tab.is_running())?;

        let Some(connection) = self.connection(&tab.connection) else {
            self.toasts.show("Pick a connection first.");
            return None;
        };
        let engine = connection.engine;
        let text = &tab.editor.text;

        let range = match request {
            RunRequest::All => Some(0..text.len()),
            RunRequest::Current => tab.editor.run_range(engine),
        };

        let range = range?;
        let sql = text[range.clone()].trim();

        if sql.is_empty() {
            return None;
        }

        let leading = text[range.clone()].len() - text[range.clone()].trim_start().len();
        Some((sql.to_owned(), sqltext::line_of(text, range.start + leading)))
    }

    /// Checks the read-only guard and the danger rules, then runs.
    pub fn run_sql(&mut self, sql: String, first_line: u32, confirm: bool) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let Some(connection) = self.connection(&tab.connection).cloned() else {
            return;
        };
        let (tab_id, in_transaction) = (tab.id, tab.in_transaction);

        if self.refuse_with_pending_edits(self.active) {
            return;
        }

        if connection.read_only {
            // The connection became read-only while this transaction was open:
            // a read-only run cannot start inside it.
            if in_transaction {
                self.toasts.show("Commit or roll back the open transaction first");
                return;
            }

            if let Err(reason) = guard::check_read_only(connection.engine, &sql) {
                let tab = self.active_tab_mut().unwrap();
                tab.fail(DbError::new(reason));
                tab.editor.error_line = None;
                return;
            }
        } else if confirm {
            let analysis = guard::analyze_writes(connection.engine, &sql);
            let prod_write = connection.env == EnvTag::Prod && analysis.writes;

            if !analysis.dangers.is_empty() || prod_write {
                self.dialogs.push(Dialog::ConfirmRun {
                    tab: tab_id,
                    sql,
                    first_line,
                    dangers: analysis.dangers,
                    connection: connection.name.clone(),
                    prod: connection.env == EnvTag::Prod,
                });
                return;
            }
        }

        self.start_run(tab_id, sql, first_line);
    }

    pub fn start_run(&mut self, tab_id: u64, sql: String, first_line: u32) {
        self.start(
            tab_id,
            Pending::Query {
                sql,
                first_line,
                asked: false,
            },
        );
    }

    /// After the question.
    pub fn start_asked_run(&mut self, tab_id: u64, sql: String, first_line: u32) {
        self.start(
            tab_id,
            Pending::Query {
                sql,
                first_line,
                asked: true,
            },
        );
    }

    fn start(&mut self, tab_id: u64, work: Pending) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };

        let session_ok = {
            let tab = &self.tabs[index];
            let old = tab.session == tab.old_session && !tab.in_transaction;
            tab.session.is_some()
                && !old
                && !matches!(tab.session_state, SessionState::Failed(_) | SessionState::Closed)
        };

        if !session_ok {
            let (connection_id, database) = {
                let tab = &self.tabs[index];
                (tab.connection.clone(), tab.database.clone())
            };
            let Some(connection) = self.connection(&connection_id).cloned() else {
                return;
            };
            let session = self.next_id();
            let request = self.connect_request(&connection, Some(database).filter(|d| !d.is_empty()));
            self.worker.send(Command::Open { session, request });
            let tab = &mut self.tabs[index];

            if let Some(old) = tab.session.replace(session) {
                self.worker.send(Command::Close { session: old });
            }

            // A plan or an export keeps the rows, which are from the old server.
            if tab.old_session.take().is_some()
                && let Some(source) = &mut tab.source
            {
                source.refused = Some(CHANGED.into());
            }

            tab.session_state = SessionState::Opening { since: Instant::now() };
            tab.error = None;
            tab.running = Some(Running {
                run_id: 0,
                started: Instant::now(),
                sql: String::new(),
                export: match &work {
                    Pending::Query { .. } | Pending::Plan { .. } => None,
                    Pending::Export(job) => Some(job.exporting()),
                },
                plan: match &work {
                    Pending::Plan { first_line, .. } => Some(*first_line),
                    Pending::Query { .. } | Pending::Export(_) => None,
                },
            });
            tab.pending = Some(work);
            return;
        }

        self.send(index, work);
    }

    fn send(&mut self, index: usize, work: Pending) {
        match work {
            Pending::Query { sql, first_line, asked } => self.send_run(index, sql, first_line, asked),
            Pending::Export(job) => self.send_export(index, job),
            Pending::Plan { sql, first_line } => self.send_explain(index, sql, first_line),
        }
    }

    // ----- Estimated plans -----

    /// Why this tab cannot ask for a plan now.
    pub fn plan_blocked(&self, index: usize) -> Option<&'static str> {
        let tab = &self.tabs[index];

        if tab.in_transaction {
            // A plan that fails can end it.
            Some(OPEN_TRANSACTION)
        } else if self.is_applying(tab.id) {
            // The rows are read again after that, which a plan would prevent.
            Some(APPLYING)
        } else {
            None
        }
    }

    /// Asks how the server would run the selection, or the statement under the
    /// cursor. Nothing runs, so this does not ask about writes.
    pub fn explain_current(&mut self) {
        let index = self.active;

        if self.active_tab().is_none_or(Tab::is_running) {
            return;
        }

        if let Some(reason) = self.plan_blocked(index) {
            self.toasts.show(reason);
            return;
        }

        let Some((sql, first_line)) = self.requested_sql(RunRequest::Current) else {
            return;
        };
        let Some(connection) = self.connection(&self.tabs[index].connection) else {
            return;
        };

        // The worker checks this again.
        match guard::check_plan(connection.engine, &sql, connection.read_only) {
            Ok(()) => {
                let tab_id = self.tabs[index].id;
                self.tabs[index].finish_cell();
                self.start(tab_id, Pending::Plan { sql, first_line });
            }
            Err(reason) => self.show_plan(index, sql, Err(DbError::new(reason)), Duration::ZERO),
        }
    }

    fn send_explain(&mut self, index: usize, sql: String, first_line: u32) {
        let run_id = self.next_id();
        let connection = self.connection(&self.tabs[index].connection);
        let read_only = connection.is_none_or(|c| c.read_only);
        let tab = &mut self.tabs[index];
        let Some(session) = tab.session else {
            return;
        };

        tab.editor.error_line = None;
        tab.running = Some(Running {
            run_id,
            started: Instant::now(),
            sql: sql.clone(),
            export: None,
            plan: Some(first_line),
        });
        self.worker.send(Command::Explain {
            session,
            run_id,
            sql,
            read_only,
        });
    }

    fn show_plan(&mut self, index: usize, sql: String, result: Result<Plan, DbError>, elapsed: Duration) {
        let connection = self.connection(&self.tabs[index].connection);
        let engine = connection.map_or(Engine::Postgres, |c| c.engine);
        let tab = &mut self.tabs[index];
        tab.editor.error_line = result.as_ref().err().and_then(|error| error.line);
        let mut plan = PlanView::new(engine, sql, result, elapsed);

        // The user began to edit a cell meanwhile.
        if tab.grid.is_editing() {
            plan.shown = false;
            self.toasts.show(if plan.result.is_ok() {
                "The plan is ready. Click Plan above the rows to see it."
            } else {
                "There is no plan. Click Plan above the rows to see why."
            });
        }

        tab.plan = Some(plan);
        self.enforce_budget();
    }

    // ----- All rows to a file -----

    /// Why all rows of the loaded result cannot be saved now.
    pub fn export_blocked(&self, index: usize) -> Option<String> {
        let tab = &self.tabs[index];

        if tab.is_running() {
            return Some("Wait until the query has finished.".into());
        }

        let Some(source) = &tab.source else {
            return Some("Run the query first.".into());
        };

        if let Some(reason) = &source.refused {
            return Some(reason.clone());
        }

        let known = source.table || source.connection.is_some();

        if tab.session != Some(source.session) || !matches!(tab.session_state, SessionState::Ready) || !known {
            return Some(CHANGED.into());
        }

        self.tab_busy(index)
    }

    /// Why no export can start in this tab now, whatever the query is.
    fn tab_busy(&self, index: usize) -> Option<String> {
        let tab = &self.tabs[index];
        let read_only = self.connection(&tab.connection).is_none_or(|c| c.read_only);

        if read_only && tab.in_transaction {
            Some("Commit or roll back the open transaction first.".into())
        } else if self.is_applying(tab.id) {
            Some(APPLYING.into())
        } else {
            None
        }
    }

    /// Whether new rows will replace the loaded ones, and changes to them.
    pub fn edits_locked(&self, index: usize) -> bool {
        self.tabs[index].is_loading() || self.is_applying(self.tabs[index].id)
    }

    pub fn is_applying(&self, tab_id: u64) -> bool {
        self.apply_runs.values().any(|id| *id == tab_id)
    }

    /// Why this SQL of the active tab cannot be saved to a file.
    pub fn sql_export_blocked(&self, sql: &str) -> Option<String> {
        let engine = self.connection(&self.active_tab()?.connection)?.engine;
        guard::check_export(engine, sql).err().or(self.tab_busy(self.active))
    }

    /// Reads the loaded result again and saves all of its rows.
    pub fn export_all_rows(&mut self, tab_id: u64, target: PathBuf) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };

        // It may have changed while the file dialog was open.
        if let Some(reason) = self.export_blocked(index) {
            self.toasts.show(reason);
            return;
        }

        if let Some(source) = &self.tabs[index].source {
            let job = ExportJob {
                sql: source.sql.clone(),
                target,
                connection: source.connection.filter(|_| !source.table),
                first_line: None,
                note: source.note,
            };
            self.start(tab_id, Pending::Export(job));
        }
    }

    /// Runs a query of the active tab and saves its rows without showing them.
    pub fn run_to_file(&mut self, sql: String, first_line: u32, target: PathBuf) {
        let Some(tab) = self.active_tab().filter(|t| !t.is_running()) else {
            return;
        };
        let tab_id = tab.id;
        let engine = self.connection(&tab.connection).map(|c| c.engine);
        let (sql, note) = match (&tab.kind, engine) {
            // The limit is ours, for the grid, and not the user's.
            (TabKind::Table { schema, table }, Some(engine)) if sql == tab.view_sql => (
                tab.view.select_all(engine, &qualified_name(engine, schema, table)),
                None,
            ),
            (TabKind::Table { .. }, _) => (sql, Some(OWN_LIMIT)),
            (TabKind::Query, _) => (sql, None),
        };
        let job = ExportJob {
            sql,
            target,
            connection: None,
            first_line: Some(first_line),
            note,
        };
        self.start(tab_id, Pending::Export(job));
    }

    fn send_export(&mut self, index: usize, job: ExportJob) {
        let run_id = self.next_id();
        let tab = &mut self.tabs[index];
        let Some(session) = tab.session else {
            return;
        };

        tab.exported = None;
        tab.running = Some(Running {
            run_id,
            started: Instant::now(),
            sql: job.sql.clone(),
            export: Some(job.exporting()),
            plan: None,
        });
        self.worker.send(Command::Export {
            session,
            run_id,
            sql: job.sql,
            target: job.target,
            connection: job.connection,
        });
    }

    fn on_exported(
        &mut self,
        session: SessionId,
        run_id: u64,
        result: Result<Exported, DbError>,
        elapsed: Duration,
        in_transaction: bool,
        transaction_lost: bool,
    ) {
        let Some(index) = self.tabs.iter().position(|t| t.session == Some(session)) else {
            return;
        };
        let tab = &mut self.tabs[index];
        let Some(running) = tab.running.take_if(|r| r.run_id == run_id) else {
            return;
        };
        let Some(export) = running.export else {
            return;
        };

        let rolled_back = transaction_lost || (tab.in_transaction && !in_transaction);
        tab.in_transaction = in_transaction;
        let file = export.file;
        let ok = result.is_ok();
        let mut notes: Vec<String> = Vec::new();
        let mut title = None;

        if rolled_back {
            title = Some("The transaction was rolled back".to_owned());
            notes.push("The server rolled back the open transaction when the query was stopped or failed.".into());
        }

        match result {
            Ok(done) => {
                let saved = super::saved_text(done.rows, done.bytes);
                tab.exported = Some(match &done.other {
                    Some(other) => format!("Saved {saved} to {}", other.name),
                    None => format!("Saved {saved} to {file}"),
                });

                if done.rows > EXCEL_ROWS {
                    notes.push(TOO_LONG_FOR_EXCEL.into());
                }

                notes.extend(export.note.map(str::to_owned));

                if tab.pending_edits() > 0 {
                    notes.push("Your changes that are not applied yet are not in the file.".into());
                }

                if let Some(other) = &done.other {
                    let (heading, text) = super::other_name_text(&file, &saved, other);
                    title = Some(heading);
                    notes.insert(0, text);
                } else {
                    let saved = format!("Saved {saved} to {file}");

                    if notes.is_empty() {
                        self.toasts.show(saved);
                    } else {
                        title.get_or_insert(format!("Saved {file}"));
                        notes.insert(0, format!("{saved}."));
                    }
                }
            }
            Err(error) if error.is_cancelled() => {
                self.toasts.show(format!("Cancelled. {file} was not saved."));
            }
            Err(error) => {
                let error = match export.first_line {
                    Some(line) => error.with_line_offset(line),
                    None => error,
                };

                if export.first_line.is_some() {
                    tab.editor.error_line = error.line;
                }

                title = Some(format!("Could not save {file}"));
                notes.insert(0, error.message.clone());

                if error.lost {
                    tab.session_state = SessionState::Failed(error);
                }
            }
        }

        if let Some(title) = title {
            self.dialogs.push(Dialog::Notice {
                title,
                text: notes.join("\n\n"),
            });
        }

        let tab = &self.tabs[index];

        if export.first_line.is_some() && tab.kind == TabKind::Query {
            let (connection, database) = (tab.connection.clone(), tab.database.clone());
            self.history.add(&connection, &database, &running.sql, ok, elapsed);
        }

        if std::mem::take(&mut self.tabs[index].close_after_export) {
            self.close_tab(index, Answered::Nothing);
        }
    }

    fn send_run(&mut self, index: usize, sql: String, first_line: u32, asked: bool) {
        let run_id = self.next_id();
        // A table tab's own query names its limit; do not cut it shorter.
        let row_cap = match self.tabs[index].kind {
            TabKind::Table { .. } => self.settings.row_cap.max(self.tabs[index].view.limit),
            TabKind::Query => self.settings.row_cap,
        };
        let connection = self.connection(&self.tabs[index].connection);
        let read_only = connection.is_none_or(|c| c.read_only);
        let engine = connection.map(|c| c.engine);
        let prod = connection.is_some_and(|c| c.env == EnvTag::Prod);
        let tab = &mut self.tabs[index];
        let Some(session) = tab.session else {
            return;
        };

        tab.exported = None;
        tab.results.clear();
        tab.messages.clear();
        tab.error = None;
        tab.plan = None;
        tab.editor.error_line = None;
        tab.active_result = 0;
        tab.summary = None;
        tab.evicted = false;
        tab.grid.reset();
        tab.full_value = None;
        // Edits address rows by position: they do not survive new rows.
        tab.edit = None;
        tab.edit_note = None;
        tab.run_first_line = first_line;
        tab.last_sql.clone_from(&sql);
        tab.run_limit = (!sql.is_empty() && sql == tab.view_sql).then_some(tab.view.limit);

        if engine.is_none_or(|engine| guard::may_move_names(engine, &sql)) {
            tab.moved_session = Some(session);
        }

        let moved = tab.moved_session == Some(session);
        tab.source = engine.map(|engine| {
            let (sql, note) = match &tab.kind {
                TabKind::Table { schema, table } if tab.run_limit.is_some() => (
                    tab.view.select_all(engine, &qualified_name(engine, schema, table)),
                    None,
                ),
                TabKind::Table { .. } => (sql.clone(), Some(OWN_LIMIT)),
                TabKind::Query => (sql.clone(), None),
            };
            ResultSource {
                run_id,
                session,
                refused: guard::check_export(engine, &sql).err(),
                sql,
                connection: None,
                table: tab.run_limit.is_some() && !moved,
                moved,
                note,
            }
        });
        tab.source_table = match &tab.kind {
            TabKind::Query => engine.and_then(|e| crate::export::source_table(e, &sql)),
            TabKind::Table { .. } => None,
        };
        tab.running = Some(Running {
            run_id,
            started: Instant::now(),
            sql: sql.clone(),
            export: None,
            plan: None,
        });

        // On Prod every write asks first, but these modes can hide one.
        let check_modes = prod && !asked;
        let manual = tab.tx_mode == TxMode::Manual && !read_only;
        self.worker.send(Command::Execute {
            session,
            run_id,
            sql,
            options: ExecOptions {
                row_cap,
                byte_budget: BYTE_BUDGET,
                read_only,
                check_modes,
            },
            manual,
        });
    }

    pub fn cancel_active(&mut self) {
        self.cancel_tab(self.active);
    }

    fn cancel_tab(&mut self, index: usize) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };

        if tab.is_connecting() {
            // Nothing reached the server yet: drop the half-open session.
            if let Some(session) = tab.session.take() {
                self.worker.send(Command::Close { session });
            }

            tab.session_state = SessionState::Closed;
            tab.pending = None;
            tab.running = None;
            tab.messages.push("Cancelled before the connection opened.".into());

            if std::mem::take(&mut tab.close_after_export) {
                self.close_tab(index, Answered::Nothing);
            }
        } else if (tab.is_running() || self.apply_runs.values().any(|id| *id == tab.id))
            && let Some(session) = tab.session
        {
            self.worker.send(Command::Cancel { session });
        }
    }

    /// Runs the last statement of the tab again, through the same checks.
    pub fn run_again(&mut self, index: usize) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };

        if tab.is_running() || tab.last_sql.is_empty() {
            return;
        }

        let (sql, first_line) = (tab.last_sql.clone(), tab.run_first_line);
        self.active = index;
        self.run_sql(sql, first_line, true);
    }

    pub fn end_transaction(&mut self, tab_id: u64, action: TxAction) {
        if let Some(index) = self.tab_index(tab_id)
            && let Some(session) = self.tabs[index].session
        {
            self.worker.send(Command::EndTransaction { session, action });
        }
    }

    pub fn reconnect_tab(&mut self, tab_id: u64) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        let tab = &mut self.tabs[index];
        // It would connect with the old settings. The next run opens a new one.
        let edited = tab.session.is_none() || tab.session == tab.old_session;

        if edited && tab.is_running() {
            self.toasts.show("Wait until the query has finished");
            return;
        }

        tab.error = None;
        // It says that the connection is lost, and offers this.
        tab.plan
            .take_if(|plan| plan.result.as_ref().is_err_and(|error| error.lost));

        if edited {
            tab.session_state = SessionState::Closed;
            tab.in_transaction = false;

            if let Some(session) = tab.session.take() {
                self.worker.send(Command::Close { session });
            }

            self.toasts
                .show("The next run opens a new connection with the current settings.");
        } else if let Some(session) = tab.session {
            tab.session_state = SessionState::Opening { since: Instant::now() };
            self.worker.send(Command::Reconnect { session });
        }
    }

    /// Sets up editing for a table tab once its columns are known.
    pub fn prepare_table_edit(&mut self, index: usize) {
        let (schema, table, connection_id, database) = match &self.tabs[index].kind {
            TabKind::Table { schema, table } => (
                schema.clone(),
                table.clone(),
                self.tabs[index].connection.clone(),
                self.tabs[index].database.clone(),
            ),
            TabKind::Query => return,
        };

        let Some(connection) = self.connection(&connection_id).cloned() else {
            return;
        };

        let columns = self
            .cache_for(&connection_id, &database)
            .and_then(|c| c.columns_of(&schema, &table))
            .map(<[ColumnInfo]>::to_vec);
        let reads_table = crate::export::shows_rows_of(connection.engine, &self.tabs[index].last_sql, &schema, &table);
        let is_view = self
            .cache_for(&connection_id, &database)
            .is_some_and(|c| c.is_view(&schema, &table));

        let tab = &mut self.tabs[index];
        tab.edit = None;

        if connection.read_only {
            tab.edit_note = Some("Read-only connection".into());
            return;
        }

        if is_view {
            tab.edit_note = Some("Views are read-only here".into());
            return;
        }

        // Edits name the table without its database, and after a new connection
        // the name means the first one again.
        if tab.source.as_ref().is_some_and(|source| source.moved) {
            tab.edit_note = Some(
                "Read-only: this may be another table after USE or a temporary table. Open the table again to edit"
                    .into(),
            );
            return;
        }

        if let Err(note) = reads_table {
            tab.edit_note = Some(note.into());
            return;
        }

        let Some(columns) = columns else {
            tab.edit_note = Some(LOADING_COLUMNS.into());
            return;
        };

        let Some(result) = tab.results.first() else {
            return;
        };

        let keys: Vec<&ColumnInfo> = columns.iter().filter(|c| c.primary_key).collect();

        if keys.is_empty() {
            tab.edit_note = Some("Read-only: the table has no primary key".into());
            return;
        }

        let key_cols: Option<Vec<usize>> = keys
            .iter()
            .map(|k| result.table.columns.iter().position(|c| c.name == k.name))
            .collect();

        let Some(key_cols) = key_cols else {
            tab.edit_note = Some("Read-only: key columns are not in the result".into());
            return;
        };

        let editable_cols = result.table.columns.iter().map(|c| c.kind != ColKind::Binary).collect();
        tab.edit_note = None;
        tab.edit = Some(TableEdit {
            target: EditTarget {
                engine: connection.engine,
                schema: if connection.engine == Engine::MySql {
                    String::new()
                } else {
                    schema
                },
                table,
                key_columns: keys.iter().map(|k| k.name.clone()).collect(),
                column_types: columns.iter().map(|c| (c.name.clone(), c.type_name.clone())).collect(),
            },
            key_cols,
            editable_cols,
            changes: Default::default(),
            deleted: Default::default(),
            added: Vec::new(),
        });
    }

    pub fn apply_edits(&mut self, tab_id: u64, statements: Vec<crate::db::ParamStatement>) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        let tab = &self.tabs[index];

        if self.connection(&tab.connection).is_none_or(|c| c.read_only) {
            self.toasts
                .show("The connection is read-only now. Nothing was applied.");
            return;
        }

        if tab.connection_changed() {
            self.toasts.show(OLD_ROWS);
            return;
        }

        if tab.is_running() || self.is_applying(tab_id) {
            return;
        }

        let (Some(_), Some(session)) = (&tab.edit, tab.session) else {
            return;
        };

        let run_id = self.next_id();
        self.apply_runs.insert(run_id, tab_id);
        self.worker.send(Command::Apply {
            session,
            run_id,
            statements,
        });
    }

    pub fn request_full_value(&mut self, tab_id: u64, row: usize, col: usize) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        let tab = &self.tabs[index];

        if tab.connection_changed() {
            self.toasts.show(CHANGED);
            return;
        }

        let (Some(edit), Some(result), Some(session)) = (&tab.edit, tab.results.first(), tab.session) else {
            self.toasts
                .show("The full value needs a table view with a primary key.");
            return;
        };

        if tab.is_running() {
            self.toasts.show("Wait until the rows are saved.");
            return;
        }

        let key: Vec<Option<String>> = edit
            .key_cols
            .iter()
            .map(|c| result.table.get(row, *c).map(str::to_owned))
            .collect();
        let column = result.table.columns[col].name.clone();
        let statement = crate::editsql::fetch_value_statement(&edit.target, &column, &key);
        let request_id = self.next_id();
        self.value_requests.insert(request_id, (tab_id, row, col));
        self.worker.send(Command::FetchValue {
            session,
            request_id,
            statement,
        });
    }

    // ----- Events -----

    pub fn handle_events(&mut self) {
        while let Ok(event) = self.worker.events.try_recv() {
            self.handle_event(event);
        }
    }

    fn tab_by_session(&mut self, session: SessionId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.session == Some(session))
    }

    pub(super) fn handle_event(&mut self, event: Event) {
        match event {
            Event::TestResult { request_id, result } => {
                if let Some(test) = self.tests.get_mut(&request_id) {
                    test.result = Some(result);
                }
            }
            Event::Opened { session, result } => self.on_opened(session, result, None),
            Event::Reconnected {
                session,
                result,
                lost_transaction,
            } => self.on_opened(session, result, Some(lost_transaction)),
            Event::Exec { session, run_id, event } => self.on_exec(session, run_id, event),
            Event::RunFinished {
                session,
                run_id,
                result,
                elapsed,
                in_transaction,
                connection,
            } => {
                let run = |t: &Tab| t.running.as_ref().is_some_and(|r| r.run_id == run_id);

                if let Some(tab) = self.tab_by_session(session)
                    && run(tab)
                    && let Some(source) = tab.source.as_mut()
                {
                    source.connection = connection;
                }

                self.on_finished(session, run_id, result, elapsed, in_transaction);
            }
            Event::ExportProgress {
                session,
                run_id,
                progress,
            } => {
                if let Some(running) = self.tab_by_session(session).and_then(|t| t.running.as_mut())
                    && running.run_id == run_id
                    && let Some(export) = running.export.as_mut()
                {
                    export.progress = progress;
                }
            }
            Event::ExportFinished {
                session,
                run_id,
                result,
                elapsed,
                in_transaction,
                transaction_lost,
            } => self.on_exported(session, run_id, result, elapsed, in_transaction, transaction_lost),
            Event::Explained {
                session,
                run_id,
                result,
                elapsed,
                in_transaction,
                new_connection,
                transaction_lost,
            } => {
                let Some(index) = self.tabs.iter().position(|t| t.session == Some(session)) else {
                    return;
                };
                let tab = &mut self.tabs[index];
                let planned = |r: &mut Running| r.run_id == run_id && r.plan.is_some();
                let Some(running) = tab.running.take_if(planned) else {
                    return;
                };
                let (sql, first_line) = (running.sql, running.plan.unwrap_or(1));
                // Also true when only the server knew of it: then Commit and
                // Rollback appear.
                tab.in_transaction = in_transaction;

                if transaction_lost {
                    tab.messages
                        .push("The connection was lost. The server rolled back the open transaction.".into());
                    self.toasts
                        .show("Connection lost: the open transaction was rolled back");
                } else if new_connection && !result.as_ref().is_err_and(|error| error.lost) {
                    let text = "The connection was replaced. Its temporary tables and settings are gone.";
                    tab.messages.push(text.into());
                    self.toasts.show(text);
                }

                match result {
                    Err(error) if error.is_cancelled() => {
                        if !new_connection && !transaction_lost {
                            self.toasts.show("Cancelled. There is no new plan.");
                        }
                    }
                    Err(error) => {
                        let error = error.with_line_offset(first_line);

                        if error.lost {
                            self.tabs[index].session_state = SessionState::Failed(error.clone());
                        }

                        self.show_plan(index, sql, Err(error), elapsed);
                    }
                    Ok(plan) => self.show_plan(index, sql, Ok(plan), elapsed),
                }
            }
            Event::TransactionEnded {
                session,
                action,
                result,
                in_transaction,
            } => {
                let toast = match (&result, action) {
                    (Ok(()), TxAction::Commit) => "Committed".to_owned(),
                    (Ok(()), TxAction::Rollback) => "Rolled back".to_owned(),
                    (Err(error), _) => format!("Failed: {}", error.message),
                };

                let mut close = None;

                if let Some(index) = self.tabs.iter().position(|t| t.session == Some(session)) {
                    let tab = &mut self.tabs[index];
                    tab.in_transaction = in_transaction;

                    match result {
                        Ok(()) if tab.close_after_transaction => {
                            // Not again after a later commit, if a question keeps the tab.
                            tab.close_after_transaction = false;
                            close = Some(index);
                        }
                        Ok(()) => {}
                        Err(error) => {
                            tab.close_after_transaction = false;
                            tab.fail(error);
                        }
                    }
                }

                if let Some(index) = close {
                    self.close_tab(index, Answered::Nothing);
                }

                self.toasts.show(toast);
            }
            Event::Databases { session, result } => {
                if let Some(cache) = self.cache_of_session(session) {
                    match result {
                        Ok(databases) => {
                            cache.databases = databases;
                            cache.databases_error = None;
                        }
                        Err(error) => cache.databases_error = Some(error.message),
                    }
                }
            }
            Event::Schemas { session, result } => self.on_schemas(session, result),
            Event::Objects {
                session,
                schema,
                result,
            } => {
                if let Some(node) = self.cache_of_session(session).and_then(|c| c.schema_mut(&schema)) {
                    node.loading = false;

                    match result {
                        Ok(objects) => node.objects = Some(objects),
                        Err(error) => node.error = Some(error.message),
                    }
                }
            }
            Event::Columns {
                session,
                schema,
                result,
            } => {
                let Some(meta) = self.meta.iter().chain(&self.parked).find(|m| m.session == session) else {
                    return;
                };
                let (connection, database) = (meta.connection.clone(), meta.database.clone());
                let Some(node) = self.cache_of_session(session).and_then(|c| c.schema_mut(&schema)) else {
                    return;
                };
                let failed = result.is_err();

                match result {
                    Ok(columns) => node.columns = Some(by_table(columns)),
                    Err(error) => node.error = Some(error.message),
                }

                // Table tabs waiting for these columns can now offer editing.
                let waiting: Vec<usize> = (0..self.tabs.len())
                    .filter(|index| {
                        let tab = &self.tabs[*index];
                        matches!(&tab.kind, TabKind::Table { schema: s, .. } if *s == schema)
                            && tab.connection == connection
                            && tab.database == database
                            && tab.edit_note.as_deref() == Some(LOADING_COLUMNS)
                            && !tab.results.is_empty()
                    })
                    .collect();

                if failed {
                    for index in waiting {
                        self.tabs[index].edit_note = Some("Read-only: the columns could not be loaded".into());
                    }

                    return;
                }

                for index in waiting {
                    self.prepare_table_edit(index);
                }
            }
            Event::Detail {
                session,
                schema,
                table,
                result,
            } => {
                // Gone from the list when the tree was refreshed meanwhile. A
                // session answers in order, so a later answer is a newer one.
                if let Some(detail) = self
                    .cache_of_session(session)
                    .and_then(|c| c.details.get_mut(&(schema, table)))
                {
                    *detail = Loaded::answered(result);
                }
            }
            Event::Routines {
                session,
                schema,
                result,
            } => {
                if let Some(routines) = self
                    .cache_of_session(session)
                    .and_then(|c| c.schema_mut(&schema))
                    .and_then(|node| node.routines.as_mut())
                {
                    *routines = Loaded::answered(result);
                }
            }
            Event::Script { request_id, result } => self.on_script(request_id, result),
            Event::Applied {
                run_id,
                result,
                in_transaction,
                ..
            } => {
                let Some(tab_id) = self.apply_runs.remove(&run_id) else {
                    return;
                };

                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id)
                    && std::mem::replace(&mut tab.in_transaction, in_transaction)
                    && !in_transaction
                {
                    tab.messages
                        .push("The server rolled back the open transaction too.".into());
                }

                match result {
                    Ok(counts) => {
                        let total: u64 = counts.iter().sum();
                        self.toasts.show(format!(
                            "Applied {} change{} ({total} row{})",
                            counts.len(),
                            if counts.len() == 1 { "" } else { "s" },
                            if total == 1 { "" } else { "s" }
                        ));

                        if let Some(index) = self.tab_index(tab_id) {
                            let engine = self.connection(&self.tabs[index].connection).map(|c| c.engine);
                            let tab = &mut self.tabs[index];

                            if let Some(edit) = tab.edit.as_mut() {
                                edit.clear();
                            }

                            // Show the new rows: re-run the last read, never a write.
                            let (sql, first_line) = (tab.last_sql.clone(), tab.run_first_line);
                            let reads = engine.is_some_and(|e| !guard::analyze_writes(e, &sql).writes);

                            if reads && !sql.is_empty() && !tab.is_running() {
                                self.start_run(tab_id, sql, first_line);
                            }
                        }
                    }
                    Err(error) if error.is_cancelled() => self.toasts.show(APPLY_STOPPED),
                    Err(error) if error.is_maybe_saved() => {
                        if let Some(index) = self.tab_index(tab_id) {
                            self.tabs[index].fail(DbError::new(format!(
                                "{}\nLook at the table in a new tab before you apply them again.",
                                error.message
                            )));
                        }
                    }
                    Err(error) => {
                        if let Some(index) = self.tab_index(tab_id) {
                            self.tabs[index].fail(DbError::new(format!(
                                "Nothing was changed: the whole set was rolled back.\n{}",
                                error.message
                            )));
                        }
                    }
                }
            }
            Event::Value { request_id, result, .. } => {
                let Some((tab_id, row, col)) = self.value_requests.remove(&request_id) else {
                    return;
                };

                match result {
                    Ok(value) => {
                        if let Some(index) = self.tab_index(tab_id) {
                            let tab = &mut self.tabs[index];
                            tab.full_value = Some((row, col, value.unwrap_or_default()));
                            tab.show_value_panel = true;
                        }
                    }
                    Err(error) => self.toasts.show(format!("Could not load the value: {}", error.message)),
                }
            }
            Event::Probe { key, up } => {
                self.probes.insert(key, up);
            }
        }
    }

    /// `reconnect` is `Some(lost_transaction)` for a reconnect, `None` for a
    /// first open.
    fn on_opened(&mut self, session: SessionId, result: Result<ServerInfo, DbError>, reconnect: Option<bool>) {
        if let Some(meta) = self
            .meta
            .iter_mut()
            .chain(self.parked.iter_mut())
            .find(|m| m.session == session)
        {
            match result {
                Ok(info) => {
                    let recovered = reconnect.is_some()
                        && matches!(meta.state, SessionState::Opening { .. } | SessionState::Failed(_));
                    meta.state = SessionState::Ready;
                    meta.info = Some(info);

                    if reconnect.is_none() || recovered {
                        self.worker.send(Command::LoadDatabases { session });
                        self.worker.send(Command::LoadSchemas { session });
                    }

                    if recovered {
                        self.toasts.show("Reconnected");
                    }
                }
                Err(error) => meta.state = SessionState::Failed(error),
            }

            self.load_details_for(self.active);
            return;
        }

        let Some(index) = self.tabs.iter().position(|t| t.session == Some(session)) else {
            return;
        };

        let tab = &mut self.tabs[index];

        if reconnect == Some(true) && tab.in_transaction {
            tab.in_transaction = false;
            tab.messages
                .push("The connection was lost. The server rolled back the open transaction.".into());
            self.toasts
                .show("Connection lost: the open transaction was rolled back");
        }

        match result {
            Ok(_) => {
                let was_failed = matches!(tab.session_state, SessionState::Failed(_));
                tab.session_state = SessionState::Ready;

                if was_failed {
                    tab.error = None;
                    self.toasts.show("Reconnected");
                }

                if let Some(work) = tab.pending.take() {
                    self.send(index, work);
                } else if tab.is_connecting() {
                    tab.running = None;
                }
            }
            Err(error) => {
                tab.session_state = SessionState::Failed(error.clone());

                // A run in progress reports its own error when it ends.
                if tab.is_connecting() || !tab.is_running() {
                    tab.pending = None;
                    tab.running = None;
                    tab.fail(DbError { lost: true, ..error });
                }
            }
        }
    }

    fn on_schemas(&mut self, session: SessionId, result: Result<Vec<String>, DbError>) {
        let current = self.meta.as_ref().is_some_and(|m| m.session == session);

        let Some(cache) = self.cache_of_session(session) else {
            return;
        };

        cache.completion = None;

        match result {
            Ok(names) => {
                let mut old: HashMap<String, SchemaNode> =
                    cache.schemas.drain(..).map(|s| (s.name.clone(), s)).collect();
                cache.schemas = names
                    .into_iter()
                    .map(|name| {
                        old.remove(&name).unwrap_or_else(|| SchemaNode {
                            name,
                            ..Default::default()
                        })
                    })
                    .collect();
                cache.loaded = true;
                cache.error = None;

                // Open the main schema (dbo, public, or the only one).
                if let Some(first) = cache.schemas.first_mut() {
                    first.expanded = true;
                }

                if current {
                    self.load_visible_schemas();
                }
            }
            Err(error) => {
                cache.error = Some(error.message.clone());

                if error.lost
                    && current
                    && let Some(meta) = self.meta.as_mut()
                {
                    meta.state = SessionState::Failed(error);
                }
            }
        }
    }

    fn on_exec(&mut self, session: SessionId, run_id: u64, event: ExecEvent) {
        let Some(tab) = self.tab_by_session(session) else {
            return;
        };

        if !tab.running.as_ref().is_some_and(|r| r.run_id == run_id) {
            return;
        }

        match event {
            ExecEvent::ResultStarted { columns } => tab.results.push(ResultView {
                table: ResultTable::new(columns),
                capped: None,
            }),
            ExecEvent::Rows(batch) => {
                if let Some(result) = tab.results.last_mut() {
                    result.table.append(batch);
                }

                self.enforce_budget();
            }
            ExecEvent::ResultFinished { capped, .. } => {
                if let Some(result) = tab.results.last_mut() {
                    result.capped = capped;
                    result.table.shrink();
                }
            }
            ExecEvent::Affected { statement, rows } => {
                tab.messages.push(format!(
                    "{statement}: {rows} row{} affected",
                    if rows == 1 { "" } else { "s" }
                ));
                let summary = tab.summary.get_or_insert(RunSummary {
                    rows: 0,
                    capped: None,
                    elapsed: Duration::ZERO,
                    affected: None,
                    interrupted: false,
                });
                summary.affected = Some(summary.affected.unwrap_or(0) + rows);
            }
            ExecEvent::Message(message) => tab.messages.push(message),
        }
    }

    fn on_finished(
        &mut self,
        session: SessionId,
        run_id: u64,
        result: Result<(), DbError>,
        elapsed: Duration,
        in_transaction: bool,
    ) {
        let Some(index) = self.tabs.iter().position(|t| t.session == Some(session)) else {
            return;
        };

        if !self.tabs[index].running.as_ref().is_some_and(|r| r.run_id == run_id) {
            return;
        }

        let running = self.tabs[index].running.take();
        let ok = result.is_ok();
        let mut unsure = None;
        let connection_id = self.tabs[index].connection.clone();
        let database = self.tabs[index].database.clone();

        {
            let tab = &mut self.tabs[index];
            let lost_transaction = tab.in_transaction && !in_transaction && result.as_ref().is_err_and(|e| e.lost);
            tab.in_transaction = in_transaction;

            if lost_transaction {
                tab.messages
                    .push("The connection was lost. The server rolled back the open transaction.".into());
            }

            let rows = tab.results.last().map(|r| r.table.row_count()).unwrap_or(0);
            let capped = tab.results.iter().find_map(|r| r.capped);
            let affected = tab.summary.as_ref().and_then(|s| s.affected);
            tab.summary = Some(RunSummary {
                rows,
                capped,
                elapsed,
                affected,
                interrupted: !ok,
            });

            match result {
                Ok(()) => {
                    if tab.results.is_empty() && tab.messages.is_empty() {
                        tab.messages.push("Done.".into());
                    }
                }
                Err(error) if error.is_cancelled() => {
                    tab.messages
                        .push("Cancelled. The query was stopped on the server.".into());
                }
                Err(error) if error.is_unsure() => {
                    tab.messages.push(format!("Not run. {}", error.message));
                    unsure = Some(error.message);
                }
                Err(error) => {
                    tab.editor.error_line = error.line.map(|line| line + tab.run_first_line - 1);

                    if error.lost {
                        tab.session_state = SessionState::Failed(error.clone());
                    }

                    tab.messages.push(error.message.clone());
                    tab.error = Some(error);
                }
            }
        }

        if let Some(danger) = unsure
            && let Some(running) = running
        {
            let connection = self.connection(&connection_id);
            self.dialogs.push(Dialog::ConfirmRun {
                tab: self.tabs[index].id,
                sql: running.sql,
                first_line: self.tabs[index].run_first_line,
                dangers: vec![danger],
                connection: connection.map_or_else(String::new, |c| c.name.clone()),
                prod: true,
            });
            return;
        }

        if let Some(running) = running
            && !running.sql.is_empty()
            && matches!(self.tabs[index].kind, TabKind::Query)
        {
            self.history.add(&connection_id, &database, &running.sql, ok, elapsed);
        }

        if matches!(self.tabs[index].kind, TabKind::Table { .. }) && ok {
            self.prepare_table_edit(index);

            self.load_columns_for(index);
            self.load_details_for(index);
        }
    }

    /// Keeps all result cell data under the shared budget: drops the rows of
    /// the hidden tab seen longest ago.
    pub(super) fn enforce_budget(&mut self) {
        loop {
            let total: usize = self.tabs.iter().map(Tab::result_bytes).sum();

            if total <= BYTE_BUDGET {
                return;
            }

            let victim = self
                .tabs
                .iter()
                .enumerate()
                .filter(|(i, t)| *i != self.active && t.result_bytes() > 0 && !t.is_running() && t.pending_edits() == 0)
                .min_by_key(|(_, t)| t.last_viewed)
                .map(|(i, _)| i);

            let Some(victim) = victim else {
                return;
            };

            let tab = &mut self.tabs[victim];

            if tab.plan.take_if(|plan| plan.result.is_ok()).is_some() {
                let text = "The plan was dropped to keep memory low. Ask for it again with Ctrl+L.";
                tab.messages.push(text.into());
                continue;
            }

            for result in &mut tab.results {
                result.table.clear_rows();
            }

            tab.evicted = true;
            tab.edit = None;
        }
    }

    // ----- Saved state -----

    /// Remembers the tabs. Before the window closes, `try_save_state` must work.
    pub fn save_state(&self) {
        let _ = self.try_save_state();
    }

    pub(super) fn try_save_state(&self) -> Result<(), String> {
        let state = SavedState {
            tabs: self
                .tabs
                .iter()
                .filter(|t| t.kind == TabKind::Query)
                .map(|t| SavedTab {
                    title: t.title.clone(),
                    sql: t.editor.text.clone(),
                    connection: Some(t.connection.clone()).filter(|c| !c.is_empty()),
                    database: Some(t.database.clone()).filter(|d| !d.is_empty()),
                    file: t.file.as_ref().map(TabFile::to_saved),
                })
                .collect(),
            // Counted among the tabs that are saved.
            active_tab: self
                .tabs
                .iter()
                .take(self.active)
                .filter(|t| t.kind == TabKind::Query)
                .count(),
        };
        config::save_state(&self.dirs, &state)
    }

    fn restore_tabs(&mut self) {
        let state = config::load_state(&self.dirs);

        for saved in state.tabs {
            let id = self.next_id();
            let connection = saved
                .connection
                .filter(|c| self.connection(c).is_some())
                .or_else(|| self.current.clone())
                .unwrap_or_default();
            let database = saved
                .database
                .filter(|_| !connection.is_empty())
                .or_else(|| self.connection(&connection).map(|c| c.database.clone()))
                .unwrap_or_default();
            let file = saved.file.map(|file| TabFile::restore(file, &saved.sql));
            let mut tab = new_tab(id, saved.title, TabKind::Query, connection, database, saved.sql);
            tab.file = file;
            tab.editor.focus_next_frame = false;
            self.tabs.push(tab);
        }

        if self.tabs.is_empty() && self.current.is_some() {
            self.new_query_tab(String::new());
        }

        self.active = state.active_tab.min(self.tabs.len().saturating_sub(1));
    }

    pub fn window_title(&self) -> String {
        match (self.current_connection(), self.current_database()) {
            (Some(connection), Some(database)) if !database.is_empty() => {
                format!("{APP_NAME} — {} / {database}", connection.name)
            }
            (Some(connection), _) => format!("{APP_NAME} — {}", connection.name),
            _ => APP_NAME.to_owned(),
        }
    }
}

pub fn qualified_name(engine: Engine, schema: &str, table: &str) -> String {
    match engine {
        // The tree shows one database, which the tab is connected to.
        Engine::MySql => engine.quote_ident(table),
        _ => format!("{}.{}", engine.quote_ident(schema), engine.quote_ident(table)),
    }
}

pub(super) fn new_tab(id: u64, title: String, kind: TabKind, connection: String, database: String, sql: String) -> Tab {
    Tab {
        id,
        title,
        kind,
        connection,
        database,
        editor: EditorState::new(sql),
        session: None,
        session_state: SessionState::Closed,
        pending: None,
        running: None,
        run_first_line: 1,
        last_sql: String::new(),
        source_table: None,
        results: Vec::new(),
        source: None,
        exported: None,
        messages: Vec::new(),
        error: None,
        plan: None,
        active_result: 0,
        tx_mode: TxMode::Auto,
        in_transaction: false,
        summary: None,
        evicted: false,
        last_viewed: 0,
        grid: GridState::default(),
        edit: None,
        edit_note: None,
        view: TableView::default(),
        jump: None,
        view_sql: String::new(),
        run_limit: None,
        full_value: None,
        show_value_panel: false,
        shown_value: Default::default(),
        close_after_transaction: false,
        close_after_export: false,
        old_session: None,
        moved_session: None,
        file: None,
        saving: None,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::config::TestDir;

    #[test]
    fn reconnect_after_initial_failure_loads_sidebar_metadata() {
        let temp = TestDir::new();
        let mut app = App::new(&egui::Context::default(), temp.dirs());
        let (worker, mut commands) = WorkerHandle::for_test();
        app.worker = worker;
        let session = app.next_id();
        app.meta = Some(Meta {
            session,
            connection: "test".into(),
            database: "test".into(),
            state: SessionState::Opening { since: Instant::now() },
            info: None,
        });
        app.handle_event(Event::Opened {
            session,
            result: Err(DbError {
                unreachable: true,
                ..DbError::new("Connection refused")
            }),
        });
        assert!(matches!(app.meta.as_ref().unwrap().state, SessionState::Failed(_)));

        app.reconnect_meta();
        assert!(matches!(app.meta.as_ref().unwrap().state, SessionState::Opening { .. }));
        assert!(matches!(commands.try_recv(), Ok(Command::Reconnect { session: id }) if id == session));
        app.handle_event(Event::Reconnected {
            session,
            result: Ok(ServerInfo {
                product: "Test database".into(),
                elapsed: Duration::ZERO,
                database: "test".into(),
            }),
            lost_transaction: false,
        });

        assert!(matches!(app.meta.as_ref().unwrap().state, SessionState::Ready));
        assert!(matches!(commands.try_recv(), Ok(Command::LoadDatabases { session: id }) if id == session));
        assert!(matches!(commands.try_recv(), Ok(Command::LoadSchemas { session: id }) if id == session));
        assert!(commands.try_recv().is_err());
    }

    /// An app with one writable connection and a loaded `public.users` tab.
    pub(in crate::ui) fn app_with_table(temp: &TestDir) -> (App, tokio::sync::mpsc::UnboundedReceiver<Command>) {
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, temp.dirs());
        let (worker, commands) = WorkerHandle::for_test();
        app.worker = worker;
        let connection = Connection {
            name: "Test".into(),
            engine: Engine::Postgres,
            read_only: false,
            ..Connection::default()
        };
        let id = connection.id.clone();
        app.connections = vec![connection];
        app.current = Some(id.clone());
        app.meta = Some(Meta {
            session: app.next_id(),
            connection: id.clone(),
            database: "db".into(),
            state: SessionState::Ready,
            info: None,
        });
        let column = |name: &str, primary_key: bool| ColumnInfo {
            table: "users".into(),
            name: name.into(),
            type_name: "text".into(),
            nullable: !primary_key,
            primary_key,
        };
        let columns = by_table(vec![column("id", true), column("name", false)]);
        app.caches.insert(
            (id, "db".into()),
            SchemaCache {
                loaded: true,
                schemas: vec![SchemaNode {
                    name: "public".into(),
                    objects: Some(Vec::new()),
                    columns: Some(columns),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        app.tabs.clear();
        app.open_table("public", "users");
        finish_run(&mut app);
        (app, commands)
    }

    /// Answers the active tab's run with one row.
    pub(in crate::ui) fn finish_run(app: &mut App) {
        let session = app.active_tab().unwrap().session.unwrap();
        app.on_opened(
            session,
            Ok(ServerInfo {
                product: "Test database".into(),
                elapsed: Duration::ZERO,
                database: "db".into(),
            }),
            None,
        );
        // Opening the session starts the run that waited for it.
        let run_id = app.active_tab().unwrap().running.as_ref().unwrap().run_id;
        let columns = ["id", "name"].map(|name| crate::result::ColumnMeta {
            name: name.into(),
            type_name: "text".into(),
            kind: ColKind::Text,
        });
        let mut rows = ResultTable::new(columns.to_vec());
        rows.push_row([Some("1"), Some("Zoë")]);
        app.on_exec(
            session,
            run_id,
            ExecEvent::ResultStarted {
                columns: columns.to_vec(),
            },
        );
        app.on_exec(session, run_id, ExecEvent::Rows(rows));
        app.on_finished(session, run_id, Ok(()), Duration::ZERO, false);
    }

    fn change_name(app: &mut App) {
        let tab = app.active_tab_mut().unwrap();
        let table = &tab.results[0].table;
        tab.edit.as_mut().unwrap().set(table, 0, 1, Some("Bob".into()));
    }

    #[test]
    fn restarting_for_an_update_never_skips_unsaved_edits() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let ctx = egui::Context::default();
        let wants_restart = |app: &App| app.updater.restart.load(std::sync::atomic::Ordering::Relaxed);
        // One frame, with the window asked to close or a key pressed. True if it closes.
        let frame = |app: &mut App, close: bool, key: Option<egui::Key>| {
            let mut input = egui::RawInput::default();
            if close {
                let viewport = input.viewports.entry(egui::ViewportId::ROOT).or_default();
                viewport.events.push(egui::ViewportEvent::Close);
            }
            input.events.extend(key.map(|key| egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }));
            let mut output = ctx.run_ui(input, |ui| {
                app.guard_close(ui.ctx());
                super::super::dialogs::show(ui.ctx(), app);
            });
            output.textures_delta.clear();
            let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
            close && !commands.contains(&egui::ViewportCommand::CancelClose)
        };

        change_name(&mut app);
        app.restart(&ctx);
        assert!(!frame(&mut app, true, None));
        assert!(matches!(app.dialogs.last(), Some(Dialog::Quit)));
        assert!(wants_restart(&app));

        // Staying means that a later, ordinary quit does not start the app again.
        frame(&mut app, false, Some(egui::Key::Escape));
        assert!(app.dialogs.is_empty());
        assert!(!wants_restart(&app));

        app.active_tab_mut().unwrap().edit = None;
        app.restart(&ctx);
        assert!(frame(&mut app, true, None));
        assert!(wants_restart(&app));
    }

    #[test]
    fn pending_edits_are_never_lost_or_moved_to_other_rows() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        change_name(&mut app);

        // Neither a run nor a new order replaces the rows under the edits.
        let sql = app.active_tab().unwrap().view_sql.clone();
        app.run_sql(sql.clone(), 1, false);
        app.change_table_view(0, |view| view.sort = Some(("name".into(), true)));
        let tab = app.active_tab().unwrap();
        assert!(!tab.is_running());
        assert_eq!((tab.pending_edits(), &tab.view_sql), (1, &sql));

        // Closing asks first.
        app.close_tab(0, Answered::Nothing);
        assert_eq!(app.tabs.len(), 1);
        assert!(matches!(app.dialogs.pop(), Some(Dialog::DiscardEdits { count: 1, .. })));

        // After Revert, a run starts without the old edit state.
        app.active_tab_mut().unwrap().edit.as_mut().unwrap().clear();
        app.change_table_view(0, |view| view.sort = Some(("name".into(), true)));
        assert!(app.active_tab().unwrap().is_running());
        assert!(app.active_tab().unwrap().edit.is_none());
        finish_run(&mut app);
        let tab = app.active_tab().unwrap();
        assert!(tab.edit.is_some() && tab.view_unchanged());
        assert!(tab.view_sql.ends_with("ORDER BY \"name\" DESC LIMIT 100"));
    }

    fn jump(app: &mut App, from: u64, schema: &str, table: &str) -> u64 {
        app.open_table_where(from, schema, table, "\"id\" = 5".into());
        app.active_tab().unwrap().id
    }

    #[test]
    fn a_jump_uses_a_tab_again_only_when_it_shows_the_same_rows() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let start = app.active_tab().unwrap().id;
        let first = jump(&mut app, start, "public", "customers");
        assert_ne!(first, start);
        assert_eq!(jump(&mut app, start, "public", "customers"), first, "while it connects");
        finish_run(&mut app);
        assert_eq!(jump(&mut app, start, "public", "customers"), first);
        assert!(!app.active_tab().unwrap().is_running(), "it is not run again");

        // Whatever the user did in that tab is kept, and the jump gets its own.
        type Change = fn(&mut App, usize);
        let changes: [Change; 4] = [
            |app, index| app.change_table_view(index, |view| view.sort = Some(("name".into(), false))),
            |app, index| app.change_table_view(index, |view| view.filters.push("\"name\" = 'x'".into())),
            |app, index| app.change_table_view(index, |view| view.filters.clear()),
            |app, index| app.tabs[index].editor.set_text("SELECT 2".into()),
        ];
        let mut last = first;

        for change in changes {
            let index = app.tab_index(last).unwrap();
            change(&mut app, index);

            if app.tabs[index].is_running() {
                finish_run(&mut app);
            }

            let text = app.tabs[index].editor.text.clone();
            let next = jump(&mut app, start, "public", "customers");
            assert_ne!(next, last);
            assert_eq!(app.tabs[index].editor.text, text);
            finish_run(&mut app);
            last = next;
        }
    }

    /// The tabs of a table, in the order of the tab bar.
    fn tabs_of(app: &App, name: &str) -> Vec<u64> {
        let is = |t: &&Tab| matches!(&t.kind, TabKind::Table { table, .. } if table == name);
        app.tabs.iter().filter(is).map(|t| t.id).collect()
    }

    #[test]
    fn the_tree_opens_the_whole_table_after_a_jump() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let start = app.active_tab().unwrap().id;
        let row = jump(&mut app, start, "public", "customers");
        finish_run(&mut app);
        app.open_table("public", "customers");
        let whole = app.active_tab().unwrap().id;
        assert_ne!(whole, row);
        assert!(!app.active_tab().unwrap().editor.text.contains("WHERE"));
        finish_run(&mut app);

        // It is found again behind the tab of the jump.
        app.activate(0);
        app.open_table("public", "customers");
        assert_eq!(app.active_tab().unwrap().id, whole);

        // A filter of the user is not a jump: that tab is used as before.
        app.change_table_view(app.active, |view| view.filters.push("\"id\" > 3".into()));
        finish_run(&mut app);
        app.activate(0);
        app.open_table("public", "customers");
        assert_eq!(app.active_tab().unwrap().id, whole);
        assert_eq!(tabs_of(&app, "customers"), [row, whole]);
    }

    #[test]
    fn a_jump_reads_again_what_failed_or_is_old() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let start = app.active_tab().unwrap().id;
        let connection = app.active_tab().unwrap().connection.clone();
        let row = jump(&mut app, start, "public", "customers");
        finish_run(&mut app);

        type Change = fn(&mut App, &str);
        let changes: [Change; 4] = [
            |app, _| app.active_tab_mut().unwrap().error = Some(DbError::new("Lock request time out")),
            |app, _| app.active_tab_mut().unwrap().summary.as_mut().unwrap().interrupted = true,
            |app, _| app.active_tab_mut().unwrap().evicted = true,
            |app, connection| app.forget_sessions(connection),
        ];

        for change in changes {
            change(&mut app, &connection);
            app.activate(0);
            assert_eq!(jump(&mut app, start, "public", "customers"), row);
            assert!(app.active_tab().unwrap().is_running());
            finish_run(&mut app);
        }

        assert_eq!(jump(&mut app, start, "public", "customers"), row);
        assert!(!app.active_tab().unwrap().is_running(), "these rows are good");

        // Its transaction is still open on the old server.
        app.active_tab_mut().unwrap().in_transaction = true;
        app.forget_sessions(&connection);
        assert_ne!(jump(&mut app, start, "public", "customers"), row);
        assert_eq!(tabs_of(&app, "customers").len(), 2);
    }

    #[test]
    fn a_connection_edited_while_a_tab_connects_uses_the_new_settings() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        app.open_table("public", "customers");
        let connection = app.active_tab().unwrap().connection.clone();
        let old = app.active_tab().unwrap().session.unwrap();
        while commands.try_recv().is_ok() {}
        app.connections[0].host = "new.example".into();
        app.forget_sessions(&connection);
        let new = app.active_tab().unwrap().session.unwrap();
        assert_ne!(new, old);
        let (mut opened, mut closed) = (Vec::new(), Vec::new());

        while let Ok(command) = commands.try_recv() {
            match command {
                Command::Open { session, request } => opened.push((session, request.connection.host)),
                Command::Close { session } => closed.push(session),
                _ => {}
            }
        }

        assert!(opened.contains(&(new, "new.example".to_owned())) && closed.contains(&old));
        finish_run(&mut app);
        assert!(!app.active_tab().unwrap().connection_changed());

        // Nothing opens for a connection that is gone.
        app.open_table("public", "orders");
        app.connections.clear();
        app.forget_sessions(&connection);
        let tab = app.active_tab().unwrap();
        assert!(!tab.is_running() && tab.session.is_none() && tab.pending.is_none());
    }

    #[test]
    fn details_wait_until_the_tree_is_connected() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        let session = app.meta.as_ref().unwrap().session;
        let info = || ServerInfo {
            product: String::new(),
            elapsed: Duration::ZERO,
            database: "db".into(),
        };
        let mut asked = |app: &mut App| {
            app.activate(0);
            let mut count = 0;

            while let Ok(command) = commands.try_recv() {
                count += usize::from(matches!(command, Command::LoadDetail { .. }));
            }

            count
        };
        asked(&mut app);
        app.cache_mut().unwrap().details.clear();
        app.meta.as_mut().unwrap().state = SessionState::Opening { since: Instant::now() };
        assert_eq!(asked(&mut app), 0);
        app.on_opened(session, Err(DbError::new("Login failed")), None);
        assert_eq!(asked(&mut app), 0, "it does not log in again");
        app.on_opened(session, Ok(info()), Some(false));
        assert_eq!(asked(&mut app), 1);
    }

    #[test]
    fn a_jump_stays_on_the_connection_of_its_tab() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let (start, own) = (
            app.active_tab().unwrap().id,
            app.active_tab().unwrap().connection.clone(),
        );
        let other = Connection {
            name: "Other".into(),
            engine: Engine::SqlServer,
            ..Connection::default()
        };
        app.connections.push(other.clone());
        app.current = Some(other.id.clone());
        app.open_meta(&other, "elsewhere".into());
        jump(&mut app, start, "public", "customers");
        let tab = app.active_tab().unwrap();
        assert_eq!((&tab.connection, tab.database.as_str()), (&own, "db"));
        assert!(
            tab.editor
                .text
                .starts_with("SELECT * FROM \"public\".\"customers\" WHERE \"id\" = 5")
        );
        assert_eq!(app.meta.as_ref().unwrap().connection, own, "the tree follows");
    }

    #[test]
    fn a_run_says_when_it_takes_the_whole_batch() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        app.connections[0].engine = Engine::SqlServer;
        let long = "CREATE PROC p AS SELECT 1; SELECT 2";
        let mut run = |sql: &str, cursor: (usize, usize), request| {
            app.new_query_tab(sql.into());
            app.active_tab_mut().unwrap().editor.cursor = cursor;
            app.toasts = Default::default();
            app.run_request(request);
            assert!(app.active_tab().unwrap().is_running());
            app.toasts.last().is_some_and(|text| text.contains("next GO"))
        };
        assert!(run(long, (3, 3), RunRequest::Current));
        assert!(!run(long, (30, 30), RunRequest::Current), "only SELECT 2");
        assert!(!run(long, (0, long.len()), RunRequest::Current), "the user chose it");
        assert!(!run(long, (3, 3), RunRequest::All));
        assert!(!run("CREATE PROC p AS SELECT 1", (3, 3), RunRequest::Current));
    }

    #[test]
    fn a_mysql_database_keeps_the_name_of_the_settings() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        app.connections[0].engine = Engine::MySql;
        let (tree, start) = (app.meta.as_ref().unwrap().session, app.active_tab().unwrap().id);
        let shown = |app: &mut App, names: &[&str]| {
            let node = |name: &&str| SchemaNode {
                name: (*name).to_owned(),
                ..Default::default()
            };
            app.cache_mut().unwrap().schemas = names.iter().map(node).collect();
        };
        shown(&mut app, &["DB"]);
        app.open_table("DB", "customers");
        assert_eq!(app.active_tab().unwrap().database, "db");
        assert_eq!(app.meta.as_ref().unwrap().session, tree, "the tree stays");

        // Two databases that differ in case, on a server that tells them apart.
        shown(&mut app, &["db"]);
        jump(&mut app, start, "DB", "customers");
        assert_eq!(app.active_tab().unwrap().database, "DB");
    }

    /// MySQL names a table without its database, so the wrong connection would
    /// read and change a table of the same name.
    #[test]
    fn a_mysql_table_is_opened_in_its_own_database() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        app.connections[0].engine = Engine::MySql;
        app.tabs.clear();
        app.open_table("db", "users");
        finish_run(&mut app);
        let start = app.active_tab().unwrap().id;
        assert_eq!(app.active_tab().unwrap().database, "db");
        while commands.try_recv().is_ok() {}

        let next = jump(&mut app, start, "shop", "users");
        assert_ne!(next, start);
        assert_eq!(app.active_tab().unwrap().database, "shop");
        assert_eq!(app.meta.as_ref().unwrap().database, "shop", "the tree follows");
        let mut opened = Vec::new();

        while let Ok(command) = commands.try_recv() {
            if let Command::Open { request, .. } = command {
                opened.push(request.database().to_owned());
            }
        }

        assert_eq!(opened, ["shop", "shop"], "the tab and the tree");
        finish_run(&mut app);
        assert_eq!(jump(&mut app, start, "shop", "users"), next);

        // A connection without a database shows all of them in its tree.
        app.meta.as_mut().unwrap().database = String::new();
        app.open_table("third", "users");
        assert_eq!(app.active_tab().unwrap().database, "third");
        let sql = |app: &App| app.select_sql("shop", "users", 10);
        assert_eq!(sql(&app), "SELECT * FROM `shop`.`users` LIMIT 10");
        app.meta.as_mut().unwrap().database = "shop".into();
        assert_eq!(sql(&app), "SELECT * FROM `users` LIMIT 10");
    }

    #[test]
    fn a_table_tab_asks_for_its_foreign_keys_in_the_tree_session() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        let tree = app.meta.as_ref().unwrap().session;
        let asked = |commands: &mut tokio::sync::mpsc::UnboundedReceiver<Command>| {
            let mut asked = Vec::new();

            while let Ok(command) = commands.try_recv() {
                if let Command::LoadDetail { session, table, .. } = command {
                    asked.push((session, table));
                }
            }

            asked
        };
        assert_eq!(asked(&mut commands), [(tree, "users".to_owned())]);
        app.activate(0);
        assert_eq!(asked(&mut commands), [], "it is on its way");
        app.refresh_tree();
        assert_eq!(asked(&mut commands), [(tree, "users".to_owned())]);

        // Also on a read-only connection, which loads no columns for editing.
        app.connections[0].read_only = true;
        app.refresh_tree();
        assert_eq!(asked(&mut commands), [(tree, "users".to_owned())]);
    }

    #[test]
    fn a_table_tab_that_reads_something_else_is_not_editable() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        assert!(app.active_tab().unwrap().edit.is_some());

        app.run_sql("SELECT * FROM public.customers".into(), 1, false);
        finish_run(&mut app);
        let tab = app.active_tab().unwrap();
        assert!(tab.edit.is_none());
        assert!(tab.edit_note.as_deref().unwrap().contains("query was changed"));
    }

    #[test]
    fn a_table_tab_that_ran_use_is_not_editable() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        app.connections[0].engine = Engine::SqlServer;
        let own = app.active_tab().unwrap().view_sql.clone();
        let run = |app: &mut App, sql: &str| {
            app.run_sql(sql.into(), 1, false);
            finish_run(app);
        };
        let editable = |app: &App| app.active_tab().unwrap().edit.is_some();

        // The word alone does nothing.
        run(&mut app, "SELECT * FROM public.users WHERE name = 'use'");
        assert!(editable(&app));

        run(&mut app, "USE other");
        run(&mut app, &own);
        assert!(!editable(&app));
        let tab = app.active_tab().unwrap();
        assert!(tab.edit_note.as_deref().unwrap().contains("after USE"));
        // The columns of the table can arrive later.
        app.prepare_table_edit(app.active);
        assert!(!editable(&app));

        // The table opens in a tab of its own then.
        let count = app.tabs.len();
        app.open_table("public", "users");
        finish_run(&mut app);
        assert_eq!(app.tabs.len(), count + 1);
        assert!(editable(&app));
        app.open_table("public", "users");
        assert_eq!(app.tabs.len(), count + 1);
    }

    #[test]
    fn closing_and_saving_tabs_keeps_the_active_one() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        app.new_query_tab("SELECT 1".into());
        app.new_query_tab("SELECT 2".into());
        // The table tab is not saved, so the third tab is the second saved one.
        app.save_state();
        assert_eq!(config::load_state(&app.dirs).active_tab, 1);

        app.close_tab(0, Answered::Nothing);
        assert_eq!(app.active_tab().unwrap().editor.text, "SELECT 2");
        app.close_tab(0, Answered::Nothing);
        app.new_query_tab(String::new());
        let titles: Vec<&str> = app.tabs.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["query 2", "query 1"]);
    }

    #[test]
    fn saving_an_incomplete_result_says_what_is_missing() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let missing = |app: &App| app.active_tab().unwrap().missing_from_result(0);
        assert!(missing(&app).is_empty());

        // The table tab got as many rows as it asked for.
        app.change_table_view(0, |view| view.limit = 1);
        finish_run(&mut app);
        assert!(missing(&app)[0].contains("first 1 rows"));

        // Text typed after the run does not change what the rows are.
        app.active_tab_mut().unwrap().editor.set_text("SELECT 1".into());
        assert!(missing(&app)[0].contains("first 1 rows"));
        app.change_table_view(0, |view| view.limit = 100);
        finish_run(&mut app);
        assert!(missing(&app).is_empty());

        for (capped, text) in [
            (Capped::RowCap(1000), "limit of 1,000 rows"),
            (Capped::ByteBudget, "40 MB"),
        ] {
            app.active_tab_mut().unwrap().results[0].capped = Some(capped);
            assert!(missing(&app)[0].contains(text));
        }

        let result = &mut app.active_tab_mut().unwrap().results[0];
        result.capped = None;
        result
            .table
            .push_cells([Some("2".into()), Some(crate::result::cut_long(&"x".repeat(5000)))]);
        assert_eq!(missing(&app).len(), 1);
        assert!(missing(&app)[0].starts_with("1 long value is shortened"));

        // A run that is still going, then cancelled.
        app.run_sql("SELECT * FROM public.users".into(), 1, false);
        let tab = app.active_tab().unwrap();
        let session = tab.session.unwrap();
        let run_id = tab.running.as_ref().unwrap().run_id;
        let columns = tab.results.first().map(|r| r.table.columns.clone()).unwrap_or_default();
        app.on_exec(session, run_id, ExecEvent::ResultStarted { columns });
        assert!(missing(&app)[0].contains("still running"));
        app.on_finished(session, run_id, Err(DbError::cancelled()), Duration::ZERO, false);
        assert!(missing(&app)[0].contains("stopped before it finished"));
    }

    #[test]
    fn a_saved_file_is_reported_once_it_is_written() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let ctx = egui::Context::default();
        let mut save = |path: PathBuf| {
            app.save_file(path, "id\r\n1\r\n".into(), 1_204);
            let started = Instant::now();

            while !app.saves.is_empty() {
                assert!(started.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(5));
                app.follow_saves(&ctx);
            }

            match app.dialogs.pop() {
                Some(Dialog::Notice { title, .. }) => title,
                _ => app.toasts.last().unwrap().to_owned(),
            }
        };
        let path = temp.dirs().root.join("users.csv");
        assert_eq!(save(path.clone()), "Saved 1,204 rows");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "id\r\n1\r\n");

        let nowhere = temp.dirs().root.join("missing").join("users.csv");
        assert_eq!(save(nowhere), "Could not save users.csv");
    }

    #[test]
    fn closing_the_window_waits_for_a_file() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let ctx = egui::Context::default();
        let start = |app: &mut App| {
            let (finish, result) = std::sync::mpsc::channel();
            app.saves.push(Save {
                file: "users.csv".into(),
                kind: SaveKind::Csv { rows: 1, result },
            });
            finish
        };
        // One frame; returns whether the window may close, and asked to.
        let frame = |app: &mut App, close: bool| {
            let mut input = egui::RawInput::default();
            let viewport = input.viewports.entry(egui::ViewportId::ROOT).or_default();
            viewport.events.extend(close.then_some(egui::ViewportEvent::Close));
            let mut output = ctx.run_ui(input, |ui| {
                app.follow_saves(ui.ctx());
                app.guard_close(ui.ctx());
            });
            output.textures_delta.clear();
            let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
            let held = commands.contains(&egui::ViewportCommand::CancelClose);
            (close && !held, commands.contains(&egui::ViewportCommand::Close))
        };

        assert_eq!(frame(&mut app, true), (true, false), "nothing to wait for");

        let finish = start(&mut app);
        assert_eq!(frame(&mut app, true), (false, false));
        assert!(matches!(app.dialogs[..], [Dialog::FinishingSaves]));
        assert_eq!(frame(&mut app, false), (false, false));
        finish.send(Ok(None)).unwrap();
        assert_eq!(frame(&mut app, false), (false, true), "closes by itself");
        assert!(app.dialogs.is_empty());

        // A failure keeps the window open, and no update restarts it later.
        let finish = start(&mut app);
        app.updater.restart.store(true, std::sync::atomic::Ordering::Relaxed);
        frame(&mut app, true);
        finish.send(Err("The disk is full.".into())).unwrap();
        assert_eq!(frame(&mut app, false), (false, false));
        assert!(matches!(&app.dialogs[..], [Dialog::Notice { text, .. }] if text == "The disk is full."));
        assert!(!app.updater.restart.load(std::sync::atomic::Ordering::Relaxed));

        // Unsaved work is still asked about after the file.
        app.dialogs.clear();
        let finish = start(&mut app);
        app.active_tab_mut().unwrap().in_transaction = true;
        frame(&mut app, true);
        finish.send(Ok(None)).unwrap();
        frame(&mut app, false);
        assert_eq!(frame(&mut app, true), (false, false));
        assert!(matches!(app.dialogs[..], [Dialog::Quit]));
    }

    #[test]
    fn the_incomplete_file_question_follows_the_run_behind_it() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let ctx = egui::Context::default();
        let frame = |app: &mut App| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                super::super::dialogs::show(ui.ctx(), app);
            });
            output.textures_delta.clear();
        };
        let ask = |app: &mut App| {
            let tab = app.active_tab().unwrap();
            let dialog = Dialog::SaveIncomplete {
                tab: tab.id,
                result: 0,
                run: tab.source.as_ref().map(|s| s.run_id),
                missing: tab.missing_from_result(0),
                loading: tab.is_loading(),
            };
            app.dialogs.push(dialog);
        };

        app.run_sql("SELECT * FROM public.users".into(), 1, false);
        let tab = app.active_tab().unwrap();
        let (session, run_id) = (tab.session.unwrap(), tab.running.as_ref().unwrap().run_id);
        app.on_exec(session, run_id, ExecEvent::ResultStarted { columns: Vec::new() });
        ask(&mut app);
        frame(&mut app);
        assert!(
            matches!(app.dialogs.last(), Some(Dialog::SaveIncomplete { missing, .. }) if missing[0].contains("still running"))
        );

        // The run hits the row limit while the question is open.
        let capped = Some(Capped::RowCap(1000));
        app.on_exec(session, run_id, ExecEvent::ResultFinished { rows: 1000, capped });
        app.on_finished(session, run_id, Ok(()), Duration::ZERO, false);
        frame(&mut app);
        let Some(Dialog::SaveIncomplete { missing, .. }) = app.dialogs.last() else {
            panic!("the question closed");
        };
        assert_eq!(missing.len(), 1);
        assert!(missing[0].contains("limit of 1,000 rows"));

        // A new run drops the rows, so there is nothing left to save.
        app.run_sql("SELECT 1".into(), 1, false);
        frame(&mut app);
        assert!(app.dialogs.is_empty());

        // Not even when the new rows arrive before the next frame.
        finish_run(&mut app);
        ask(&mut app);
        app.run_sql("SELECT 2".into(), 1, false);
        finish_run(&mut app);
        assert_eq!(app.active_tab().unwrap().results.len(), 1);
        frame(&mut app);
        assert!(app.dialogs.is_empty());
    }

    /// The export that was sent last: its run, SQL and connection.
    fn sent_export(
        commands: &mut tokio::sync::mpsc::UnboundedReceiver<Command>,
    ) -> Option<(SessionId, u64, String, Option<u64>)> {
        let mut sent = None;

        while let Ok(command) = commands.try_recv() {
            if let Command::Export {
                session,
                run_id,
                sql,
                connection,
                ..
            } = command
            {
                sent = Some((session, run_id, sql, connection));
            }
        }

        sent
    }

    fn end_export(app: &mut App, session: SessionId, run_id: u64, result: Result<u64, DbError>, in_transaction: bool) {
        app.handle_event(Event::ExportFinished {
            session,
            run_id,
            result: result.map(|rows| Exported {
                rows,
                bytes: 2048,
                other: None,
            }),
            elapsed: Duration::ZERO,
            in_transaction,
            transaction_lost: false,
        });
    }

    fn notice(app: &mut App) -> (String, String) {
        match app.dialogs.pop() {
            Some(Dialog::Notice { title, text }) => (title, text),
            _ => panic!("no notice"),
        }
    }

    /// A query tab with a result that came over connection 5.
    fn app_with_query(app: &mut App, sql: &str) {
        app.new_query_tab(sql.into());
        app.run_sql(sql.into(), 1, false);
        finish_run(app);
        let source = app.active_tab_mut().unwrap().source.as_mut().unwrap();
        assert_eq!(source.connection, None);
        source.connection = Some(5);
    }

    #[test]
    fn a_table_is_exported_whole_and_the_loaded_rows_stay() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        app.change_table_view(0, |view| {
            view.filters.push("\"id\" > '1'".into());
            view.sort = Some(("name".into(), true));
        });
        finish_run(&mut app);
        change_name(&mut app);
        // Text typed after the run does not count.
        app.active_tab_mut().unwrap().editor.set_text("DELETE FROM x".into());
        let tab_id = app.active_tab().unwrap().id;
        assert_eq!(app.export_blocked(0), None);
        app.export_all_rows(tab_id, "C:/files/users.csv".into());

        let (session, run_id, sql, connection) = sent_export(&mut commands).unwrap();
        assert_eq!(
            sql,
            "SELECT * FROM \"public\".\"users\" WHERE \"id\" > '1' ORDER BY \"name\" DESC"
        );
        assert_eq!(connection, None, "a table can be read over any connection");
        let tab = app.active_tab().unwrap();
        assert_eq!(tab.exporting().unwrap().file, "users.csv");
        assert!(!tab.is_loading() && tab.missing_from_result(0).is_empty());
        assert!(app.export_blocked(0).is_some());

        // Events of another run are not for this one.
        let progress = Progress {
            rows: 10,
            ..Default::default()
        };
        for (run_id, rows) in [(run_id + 100, 0), (run_id, 10)] {
            app.handle_event(Event::ExportProgress {
                session,
                run_id,
                progress,
            });
            assert_eq!(app.active_tab().unwrap().exporting().unwrap().progress.rows, rows);
        }
        end_export(&mut app, session, run_id + 100, Ok(1), false);
        assert!(app.active_tab().unwrap().is_running());

        end_export(&mut app, session, run_id, Ok(1_048_576), false);
        let (title, text) = notice(&mut app);
        assert_eq!(title, "Saved users.csv");
        assert!(text.starts_with("Saved 1,048,576 rows (2.0 KB) to users.csv."));
        assert!(text.contains("Excel") && text.contains("not applied yet"), "{text}");
        let tab = app.active_tab().unwrap();
        assert!(!tab.is_running());
        assert_eq!((tab.pending_edits(), tab.results[0].table.row_count()), (1, 1));

        // Good news without remarks is a short message.
        app.active_tab_mut().unwrap().edit.as_mut().unwrap().clear();
        app.export_all_rows(tab_id, "users.csv".into());
        let (session, run_id, ..) = sent_export(&mut commands).unwrap();
        end_export(&mut app, session, run_id, Ok(1), false);
        assert!(app.dialogs.is_empty());
        assert_eq!(app.toasts.last(), Some("Saved 1 row (2.0 KB) to users.csv"));
    }

    #[test]
    fn a_changed_table_query_is_exported_as_written() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        let sql = "SELECT * FROM public.users LIMIT 7";
        app.run_sql(sql.into(), 1, false);
        finish_run(&mut app);
        app.active_tab_mut().unwrap().source.as_mut().unwrap().connection = Some(5);
        let tab_id = app.active_tab().unwrap().id;
        app.export_all_rows(tab_id, "users.csv".into());
        let (session, run_id, sent, connection) = sent_export(&mut commands).unwrap();
        assert_eq!((sent.as_str(), connection), (sql, Some(5)));
        end_export(&mut app, session, run_id, Ok(7), false);
        assert!(notice(&mut app).1.contains("limit was kept"));
    }

    #[test]
    fn a_result_is_exported_only_where_it_came_from() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        let blocked = |app: &App| app.export_blocked(app.active).unwrap_or_default();

        for sql in ["DELETE FROM t", "SELECT 1; SELECT 2"] {
            app_with_query(&mut app, sql);
            assert!(blocked(&app).starts_with("Only "), "{}", blocked(&app));
        }

        app_with_query(&mut app, "SELECT 1");
        assert_eq!(blocked(&app), "");
        let tab_id = app.active_tab().unwrap().id;
        app.export_all_rows(tab_id, "a.csv".into());
        let (session, run_id, _, connection) = sent_export(&mut commands).unwrap();
        assert_eq!(connection, Some(5));
        end_export(&mut app, session, run_id, Err(DbError::cancelled()), false);
        assert_eq!(app.toasts.last(), Some("Cancelled. a.csv was not saved."));

        // The number comes with the end of the run.
        app.run_sql("SELECT 1".into(), 1, false);
        let run_id = app.active_tab().unwrap().running.as_ref().unwrap().run_id;
        assert!(blocked(&app).contains("has finished"));
        app.handle_event(Event::RunFinished {
            session,
            run_id,
            result: Ok(()),
            elapsed: Duration::ZERO,
            in_transaction: false,
            connection: Some(6),
        });
        assert_eq!(app.active_tab().unwrap().source.as_ref().unwrap().connection, Some(6));
        assert_eq!(blocked(&app), "");

        // A connection that became read-only cannot run inside the transaction.
        app.connections[0].read_only = true;
        assert_eq!(blocked(&app), "");
        app.active_tab_mut().unwrap().in_transaction = true;
        assert!(blocked(&app).contains("Commit or roll back"));
        assert!(
            app.sql_export_blocked("SELECT 1")
                .unwrap()
                .contains("Commit or roll back")
        );
        app.active_tab_mut().unwrap().in_transaction = false;

        // Another database, or a connection that was edited.
        let connection = app.active_tab().unwrap().connection.clone();
        app.rebind_active_tab(connection, "other".into());
        assert!(blocked(&app).contains("closed or changed"));
        app.export_all_rows(tab_id, "a.csv".into());
        assert!(sent_export(&mut commands).is_none());
    }

    #[test]
    fn an_edited_connection_does_not_export_older_rows() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let blocked = |app: &App| app.export_blocked(app.active).unwrap_or_default();
        app_with_query(&mut app, "SELECT 1");
        let connection = app.active_tab().unwrap().connection.clone();

        // The open transaction keeps the session on the old server.
        app.active_tab_mut().unwrap().in_transaction = true;
        assert_eq!(blocked(&app), "");
        app.forget_sessions(&connection);
        assert!(app.active_tab().unwrap().session.is_some());
        assert!(blocked(&app).contains("closed or changed"));

        // The same while the query runs. A run after the edit counts again.
        app.run_sql("SELECT 1".into(), 1, false);
        app.forget_sessions(&connection);
        finish_run(&mut app);
        app.active_tab_mut().unwrap().source.as_mut().unwrap().connection = Some(5);
        assert!(blocked(&app).contains("closed or changed"));
        app.active_tab_mut().unwrap().in_transaction = true;
        app_with_query(&mut app, "SELECT 1");
        assert_eq!(blocked(&app), "");
    }

    #[test]
    fn two_tabs_export_at_the_same_time() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        let first = app.active_tab().unwrap().id;
        app.export_all_rows(first, "a.csv".into());
        let a = sent_export(&mut commands).unwrap();
        app_with_query(&mut app, "SELECT 1");
        let second = app.active_tab().unwrap().id;
        app.export_all_rows(second, "b.csv".into());
        let b = sent_export(&mut commands).unwrap();
        assert_ne!((a.0, a.1), (b.0, b.1));

        end_export(&mut app, b.0, b.1, Ok(1), false);
        assert_eq!(app.toasts.last(), Some("Saved 1 row (2.0 KB) to b.csv"));
        let index = app.tab_index(first).unwrap();
        assert_eq!(app.tabs[index].exporting().unwrap().file, "a.csv");
        end_export(&mut app, a.0, a.1, Err(DbError::cancelled()), false);
        assert_eq!(app.toasts.last(), Some("Cancelled. a.csv was not saved."));
    }

    #[test]
    fn a_lost_transaction_that_was_not_known_is_told_too() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        app.export_all_rows(app.active_tab().unwrap().id, "a.csv".into());
        let (session, run_id, ..) = sent_export(&mut commands).unwrap();
        app.handle_event(Event::ExportFinished {
            session,
            run_id,
            result: Err(DbError::cancelled()),
            elapsed: Duration::ZERO,
            in_transaction: false,
            transaction_lost: true,
        });
        assert_eq!(notice(&mut app).0, "The transaction was rolled back");
    }

    #[test]
    fn a_new_tab_can_run_straight_to_a_file() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        app.new_query_tab("\n\nSELECT 1".into());
        let (sql, line) = app.requested_sql(RunRequest::Current).unwrap();
        assert_eq!((sql.as_str(), line), ("SELECT 1", 3));
        app.run_to_file(sql.clone(), line, "a.csv".into());
        assert!(app.active_tab().unwrap().is_connecting());
        assert!(sent_export(&mut commands).is_none(), "waits for the session");

        // Cancel before the connection opens.
        app.cancel_active();
        assert!(!app.active_tab().unwrap().is_running());

        app.run_to_file(sql, line, "a.csv".into());
        let session = app.active_tab().unwrap().session.unwrap();
        let info = ServerInfo {
            product: String::new(),
            elapsed: Duration::ZERO,
            database: "db".into(),
        };
        app.on_opened(session, Ok(info), None);
        let (_, run_id, _, connection) = sent_export(&mut commands).unwrap();
        assert_eq!(connection, None);

        // An error is shown at its line in the editor.
        let error = DbError {
            line: Some(1),
            ..DbError::new("no such table")
        };
        end_export(&mut app, session, run_id, Err(error), false);
        assert_eq!(app.active_tab().unwrap().editor.error_line, Some(3));
        assert_eq!(
            notice(&mut app),
            ("Could not save a.csv".into(), "no such table".into())
        );
    }

    #[test]
    fn a_table_tab_runs_to_a_file_without_the_limit_of_the_grid() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        let (sql, line) = app.requested_sql(RunRequest::Current).unwrap();
        assert!(sql.ends_with("LIMIT 100"));
        app.run_to_file(sql, line, "a.csv".into());
        let (session, run_id, sql, _) = sent_export(&mut commands).unwrap();
        assert_eq!(sql, "SELECT * FROM \"public\".\"users\"");
        end_export(&mut app, session, run_id, Ok(1), false);
        assert!(app.dialogs.is_empty());

        let own = "SELECT * FROM public.users LIMIT 7";
        app.run_to_file(own.into(), 1, "a.csv".into());
        let (session, run_id, sql, _) = sent_export(&mut commands).unwrap();
        assert_eq!(sql, own);
        end_export(&mut app, session, run_id, Ok(7), false);
        assert!(notice(&mut app).1.contains("limit was kept"));
    }

    #[test]
    fn escape_in_a_cell_does_not_stop_an_export() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        let tab_id = app.active_tab().unwrap().id;
        app.export_all_rows(tab_id, "a.csv".into());
        let ctx = egui::Context::default();
        let mut escape = |app: &mut App| {
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.shortcuts(ui.ctx()));
            output.textures_delta.clear();
            let mut cancelled = false;
            while let Ok(command) = commands.try_recv() {
                cancelled |= matches!(command, Command::Cancel { .. });
            }
            cancelled
        };

        app.active_tab_mut().unwrap().grid.edit_for_test(0, 1);
        assert!(!escape(&mut app));
        app.active_tab_mut().unwrap().grid = GridState::default();
        assert!(escape(&mut app));
    }

    #[test]
    fn a_lost_transaction_is_told_after_an_export() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        app_with_query(&mut app, "SELECT 1");
        let tab_id = app.active_tab().unwrap().id;
        app.active_tab_mut().unwrap().in_transaction = true;
        app.export_all_rows(tab_id, "a.csv".into());
        let (session, run_id, ..) = sent_export(&mut commands).unwrap();
        end_export(&mut app, session, run_id, Err(DbError::cancelled()), false);
        assert!(!app.active_tab().unwrap().in_transaction);
        assert_eq!(notice(&mut app).0, "The transaction was rolled back");

        app.active_tab_mut().unwrap().in_transaction = true;
        app.export_all_rows(tab_id, "a.csv".into());
        let (session, run_id, ..) = sent_export(&mut commands).unwrap();
        end_export(&mut app, session, run_id, Err(DbError::lost("Gone.")), false);
        let (title, text) = notice(&mut app);
        assert_eq!(title, "Could not save a.csv");
        assert!(text.starts_with("Gone.") && text.contains("rolled back"));
        assert!(matches!(
            app.active_tab().unwrap().session_state,
            SessionState::Failed(_)
        ));
    }

    #[test]
    fn closing_during_an_export_asks_first() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        app_with_query(&mut app, "SELECT 1");
        let tab_id = app.active_tab().unwrap().id;
        app.active_tab_mut().unwrap().in_transaction = true;
        app.export_all_rows(tab_id, "a.csv".into());
        let (session, run_id, ..) = sent_export(&mut commands).unwrap();
        assert!(app.has_unsaved_work(), "quitting asks too");

        app.close_tab(app.active, Answered::Nothing);
        assert!(matches!(app.dialogs.pop(), Some(Dialog::StopExport { tab }) if tab == tab_id));
        // The user looks at another tab before answering.
        app.activate(0);
        app.stop_export_and_close(tab_id);
        assert!(app.tab_index(tab_id).is_some(), "waits until the file is gone");
        assert!(matches!(commands.try_recv(), Ok(Command::Cancel { session: id }) if id == session));

        // Then the open transaction is still asked about.
        end_export(&mut app, session, run_id, Err(DbError::cancelled()), true);
        assert!(matches!(app.dialogs.pop(), Some(Dialog::CloseTab { tab }) if tab == tab_id));

        app.active_tab_mut().unwrap();
        let index = app.tab_index(tab_id).unwrap();
        app.tabs[index].in_transaction = false;
        app.export_all_rows(tab_id, "a.csv".into());
        let (session, run_id, ..) = sent_export(&mut commands).unwrap();
        app.stop_export_and_close(tab_id);
        end_export(&mut app, session, run_id, Err(DbError::cancelled()), false);
        assert!(app.tab_index(tab_id).is_none());
    }

    #[test]
    fn text_that_may_hide_a_write_is_asked_about_on_prod() {
        let temp = TestDir::new();
        let (mut app, mut commands) = app_with_table(&temp);
        app.connections[0].engine = Engine::MySql;
        let sql = "SELECT 'a\\'; DELETE FROM users #'";
        let mut sent = |app: &mut App| {
            if app.active_tab().unwrap().is_connecting() {
                let session = app.active_tab().unwrap().session.unwrap();
                let info = ServerInfo {
                    product: String::new(),
                    elapsed: Duration::ZERO,
                    database: "db".into(),
                };
                app.on_opened(session, Ok(info), None);
            }

            std::iter::from_fn(|| commands.try_recv().ok())
                .filter_map(|command| match command {
                    Command::Execute {
                        run_id, sql, options, ..
                    } => Some((run_id, sql, options.check_modes)),
                    _ => None,
                })
                .last()
        };

        app.new_query_tab(sql.into());
        app.run_sql(sql.into(), 3, true);
        assert!(!sent(&mut app).unwrap().2, "not on Local");

        app.connections[0].env = EnvTag::Prod;
        app.new_query_tab(sql.into());
        app.run_sql(sql.into(), 3, true);
        assert!(app.dialogs.is_empty(), "it reads like a SELECT");
        let (run_id, _, check) = sent(&mut app).unwrap();
        assert!(check);
        let session = app.active_tab().unwrap().session.unwrap();
        app.handle_event(Event::RunFinished {
            session,
            run_id,
            result: Err(DbError::unsure("a backslash while sql_mode has NO_BACKSLASH_ESCAPES.")),
            elapsed: Duration::ZERO,
            in_transaction: false,
            connection: Some(1),
        });

        let Some(Dialog::ConfirmRun {
            sql: asked,
            first_line,
            dangers,
            prod,
            ..
        }) = app.dialogs.pop()
        else {
            panic!("no question");
        };
        assert_eq!((asked.as_str(), first_line, prod), (sql, 3, true));
        assert!(dangers[0].contains("cannot tell whether this only reads"));
        let tab = app.active_tab().unwrap();
        assert!(!tab.is_running() && tab.error.is_none());
        let tab = tab.id;

        // The answer is not asked for again.
        app.start_asked_run(tab, asked, first_line);
        let (_, again, check) = sent(&mut app).unwrap();
        assert_eq!((again.as_str(), check), (sql, false));
    }

    #[test]
    fn a_refused_commit_leaves_the_transaction_open() {
        let temp = TestDir::new();
        let (mut app, _commands) = app_with_table(&temp);
        let session = app.active_tab().unwrap().session.unwrap();
        app.active_tab_mut().unwrap().in_transaction = true;

        for still_open in [true, false] {
            app.handle_event(Event::TransactionEnded {
                session,
                action: TxAction::Commit,
                result: Err(DbError::new("refused")),
                in_transaction: still_open,
            });
            assert_eq!(app.active_tab().unwrap().in_transaction, still_open);
        }
    }

    #[test]
    fn restores_and_renders_tabs_with_parked_connections() {
        let temp = TestDir::new();
        let dirs = temp.dirs();
        let connections = ["First", "Second"].map(|name| Connection {
            name: name.into(),
            database: "default_db".into(),
            enabled: false,
            ..Connection::default()
        });
        config::save_connections(&dirs, &connections).unwrap();
        config::save_settings(
            &dirs,
            &Settings {
                last_connection: Some(connections[0].id.clone()),
                ..Settings::default()
            },
        )
        .unwrap();
        let tabs = connections
            .iter()
            .zip(["first_db", "second_db"])
            .map(|(connection, database)| SavedTab {
                title: connection.name.clone(),
                sql: "SELECT 1".into(),
                connection: Some(connection.id.clone()),
                database: Some(database.into()),
                file: None,
            })
            .collect();
        config::save_state(&dirs, &SavedState { tabs, active_tab: 1 }).unwrap();

        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, dirs);
        assert_eq!(app.active, 1);
        assert_eq!(app.tabs[1].connection, connections[1].id);
        assert_eq!(app.tabs[1].database, "second_db");
        assert_eq!(app.tabs[1].editor.text, "SELECT 1");
        assert!(app.current.is_none());
        assert!(app.meta.is_none());

        // Model two ready tree sessions without opening network connections.
        for (index, connection) in app.connections.iter_mut().enumerate() {
            connection.enabled = true;
            let database = app.tabs[index].database.clone();
            app.caches.insert(
                (connection.id.clone(), database.clone()),
                SchemaCache {
                    loaded: true,
                    ..SchemaCache::default()
                },
            );
            app.parked.push(Meta {
                session: index as u64 + 100,
                connection: connection.id.clone(),
                database,
                state: SessionState::Ready,
                info: None,
            });
        }

        for index in [1, 0, 1] {
            app.activate(index);
            assert_eq!(app.current.as_deref(), Some(connections[index].id.as_str()));
            assert_eq!(app.meta.as_ref().unwrap().session, index as u64 + 100);
            assert_eq!(
                app.current_database().as_deref(),
                Some(app.tabs[index].database.as_str())
            );
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::Panel::left("headless-tree").show(ui, |ui| super::super::tree::show(ui, &mut app));
                egui::CentralPanel::default().show(ui, |ui| super::super::center(ui, &mut app));
            });
            output.textures_delta.clear();
            assert!(!output.shapes.is_empty());
        }

        app.tree_filter = "dt".into();
        app.on_schemas(101, Ok(vec!["public".into(), "archive".into()]));
        let archive = &app.cache().unwrap().schemas[1];
        assert!(archive.loading);
        assert!(!archive.expanded);

        app.save_state();
        let state = config::load_state(&app.dirs);
        assert_eq!(state.active_tab, 1);
        assert_eq!(state.tabs[0].database.as_deref(), Some("first_db"));
        assert_eq!(state.tabs[1].database.as_deref(), Some("second_db"));
    }
}
