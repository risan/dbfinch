//! Database clients. One enum, a `match` per operation.

pub mod mssql;
mod mssql_messages;
pub mod mysql;
pub mod pg;
mod script;

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::config::{Connection, Engine};
use crate::csv_file::{CsvError, CsvOut, OtherName, Progress};
use crate::plan::Plan;
use crate::result::{Capped, ColumnMeta, ResultTable};
use crate::sqltext::strip_leading_comments;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const APPLICATION_NAME: &str = "DBFinch";

/// Everything needed to open one connection.
#[derive(Clone)]
pub struct ConnectRequest {
    pub connection: Connection,
    pub password: Option<String>,
    /// Overrides `connection.database` (the database picker).
    pub database: Option<String>,
    /// The resolved CA file, when the connection names one.
    pub ca_path: Option<PathBuf>,
    pub timeout: Duration,
}

impl ConnectRequest {
    pub fn database(&self) -> &str {
        self.database.as_deref().unwrap_or(&self.connection.database)
    }
}

#[derive(Clone, Debug)]
pub struct ServerInfo {
    /// For example "PostgreSQL 17.2" or "SQL Server 2022".
    pub product: String,
    pub elapsed: Duration,
    pub database: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DbError {
    pub message: String,
    /// 1-based line in the text that was sent, when the server names one.
    pub line: Option<u32>,
    /// The connection is gone; offer "Reconnect".
    pub lost: bool,
    /// A network error prevented opening the connection.
    pub unreachable: bool,
}

impl DbError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            line: None,
            lost: false,
            unreachable: false,
        }
    }

    pub fn lost(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            line: None,
            lost: true,
            unreachable: false,
        }
    }

    /// The user stopped the query: not a failure.
    pub fn cancelled() -> Self {
        Self::new(CANCELLED)
    }

    pub fn is_cancelled(&self) -> bool {
        self.message == CANCELLED && !self.lost
    }

    /// Nothing ran, because it could be a write that nobody was asked about.
    pub fn unsure(reason: &str) -> Self {
        Self::new(format!("{UNSURE}, because it has {reason}"))
    }

    pub fn is_unsure(&self) -> bool {
        self.message.starts_with(UNSURE)
    }

    /// Changes were sent to be saved, but not even an error came back.
    pub fn maybe_saved(cause: &str) -> Self {
        Self::lost(format!("{MAYBE_SAVED}\n{cause}"))
    }

    pub fn is_maybe_saved(&self) -> bool {
        self.lost && self.message.starts_with(MAYBE_SAVED)
    }

    pub fn with_line_offset(mut self, first_line: u32) -> Self {
        if let Some(line) = self.line {
            let moved = line + first_line - 1;
            self.line = Some(moved);
            // SQL Server puts the line in the text too; keep the two the same.
            self.message = self
                .message
                .replacen(&format!(", Line {line}\n"), &format!(", Line {moved}\n"), 1);
        }

        self
    }
}

fn is_unreachable_tcp_error(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectionRefused
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown
    )
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub type DbResult<T> = Result<T, DbError>;

const CANCELLED: &str = "Cancelled.";
const UNSURE: &str = "DBFinch cannot tell whether this only reads";
const MAYBE_SAVED: &str = "The server did not say whether it saved your changes.";
const NO_COLUMNS: &str = "The query returned no columns, so there is nothing to save.";
pub const OPEN_TRANSACTION: &str = "Commit or roll back the open transaction first.";
const NO_PLAN: &str = "The server did not answer with a plan.";
const ONE_RESULT: &str = "The query returned more than one result. Only one can be saved to a file.";

/// Gives every connection to a server its own number.
fn connection_number() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

/// A savepoint for an export or a plan. MySQL replaces an older savepoint of the
/// same name, so this one must never be the user's.
fn own_savepoint() -> String {
    format!("dbfinch_{}", crate::config::new_id())
}

/// The server undoes them itself once the connection is gone.
const EDITS_NOT_UNDONE: &str = "The connection was closed, because it could not undo your changes";

/// Why a plan cost the connection, with what had gone wrong before.
fn not_undone<T>(reason: &str, error: &DbError, outcome: &DbResult<T>) -> DbError {
    let mut text = format!("{reason}: {}", error.message);

    if let Err(first) = outcome
        && !first.is_cancelled()
    {
        text.push_str(&format!("\nBefore that: {}", first.message));
    }

    DbError::lost(text)
}

/// Waits for a short command around an export, a plan or edits. A cancel does not cut it off at
/// once, because the session would be lost with it.
async fn settle<T>(work: impl Future<Output = DbResult<T>>, cancel: &CancellationToken) -> DbResult<T> {
    const AFTER_CANCEL: Duration = Duration::from_secs(5);
    let give_up = async {
        cancel.cancelled().await;
        tokio::time::sleep(AFTER_CANCEL).await;
    };

    tokio::select! {
        biased;
        done = work => done,
        () = give_up => Err(DbError::lost("The server did not answer, so the connection was closed.")),
    }
}

/// Saves a set of edits. A cancel comes too late for that, so it only ends the
/// wait for a server that does not answer. Then the edits may be saved.
async fn save_edits(commit: impl Future<Output = DbResult<()>>, cancel: &CancellationToken) -> DbResult<()> {
    settle(commit, cancel).await.map_err(|error| {
        if error.lost {
            DbError::maybe_saved(&error.message)
        } else {
            error
        }
    })
}

/// Streamed results of one run.
#[derive(Debug)]
pub enum ExecEvent {
    ResultStarted { columns: Vec<ColumnMeta> },
    Rows(ResultTable),
    ResultFinished { rows: usize, capped: Option<Capped> },
    Affected { statement: String, rows: u64 },
    Message(String),
}

pub type Sink<'a> = &'a mut (dyn FnMut(ExecEvent) + Send);

#[derive(Clone, Copy, Debug)]
pub struct ExecOptions {
    pub row_cap: usize,
    pub byte_budget: usize,
    /// Run inside a server-side read-only transaction (PostgreSQL, MySQL).
    pub read_only: bool,
    /// Nobody was asked about this text, because it seemed to only read. Refuse it
    /// if the session makes the server read it in another way (MySQL).
    pub check_modes: bool,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            row_cap: crate::config::DEFAULT_ROW_CAP,
            byte_budget: crate::result::BYTE_BUDGET,
            read_only: false,
            check_modes: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    Table,
    View,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DbObject {
    pub name: String,
    pub kind: ObjectKind,
    pub row_estimate: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnInfo {
    pub table: String,
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub primary_key: bool,
}

/// What the tree shows of a table besides its columns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableDetail {
    pub indexes: Vec<IndexInfo>,
    pub foreign_keys: Vec<ForeignKey>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexInfo {
    pub name: String,
    /// Names or expressions as they are shown, with the length of a prefix and
    /// ` DESC`.
    pub columns: Vec<String>,
    /// Columns that the index only carries along.
    pub included: Vec<String>,
    pub unique: bool,
    pub primary_key: bool,
    /// Set when it is not the usual kind: `gin`, `columnstore`, `FULLTEXT`.
    pub method: Option<String>,
    /// The condition of an index on some of the rows.
    pub filter: Option<String>,
    /// Why the server does not use it: `disabled`, `invalid`, `invisible`.
    pub unused: Option<&'static str>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    /// In MySQL this is a database.
    pub ref_schema: String,
    pub ref_table: String,
    /// In the order of `columns`.
    pub ref_columns: Vec<String>,
    /// `None` when the server refuses the change.
    pub on_delete: Option<String>,
    pub on_update: Option<String>,
    /// The last column is a period that rows of the other table must cover, so
    /// they are not found by an equal value.
    pub period: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RoutineKind {
    Procedure,
    Function,
}

/// A stored procedure or function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Routine {
    pub name: String,
    /// As shown, such as `x int, y text`. PostgreSQL tells functions of the
    /// same name apart by them.
    pub arguments: String,
    pub kind: RoutineKind,
    /// The number of the function in PostgreSQL.
    pub id: Option<u32>,
}

/// A line of comment. Names in it come from the database, and a line break in
/// one would end the comment.
fn comment_line(text: &str) -> String {
    let safe = |c: char| {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            ' '
        } else {
            c
        }
    };
    let text: String = text.chars().map(safe).collect();
    format!("-- {text}\n")
}

/// Says what a script lacks. Empty when it has everything.
fn left_out(things: &[String]) -> String {
    match things {
        [] => String::new(),
        things => comment_line(&format!("Not in this script: {}", things.join(", "))),
    }
}

/// What a CREATE script is wanted of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptOf {
    Table(String),
    View(String),
    Routine(Routine),
}

impl ScriptOf {
    pub fn name(&self) -> &str {
        match self {
            ScriptOf::Table(name) | ScriptOf::View(name) => name,
            ScriptOf::Routine(routine) => &routine.name,
        }
    }
}

const OBJECT_GONE: &str = "It no longer exists. Refresh the tree.";
const MAY_NOT_READ: &str = "Your user may not read this definition.";
const TABLE_GONE: &str = "The table no longer exists. Refresh the tree.";
const TABLE_LOCKED: &str = "Another session is changing this or another table. Try again when it is done.";

/// Says in plain words that a lock kept the server from answering.
fn explain_lock(engine: Engine, error: DbError) -> DbError {
    let locked = match engine {
        Engine::SqlServer => error.message.starts_with("Msg 1222,"),
        Engine::Postgres => error.message.ends_with("SQLSTATE: 55P03"),
        Engine::MySql => error.message.starts_with("ERROR 1205 "),
    };

    if locked { DbError::new(TABLE_LOCKED) } else { error }
}

/// A statement with text parameters (cell edits, full-value fetch).
#[derive(Clone, Debug, PartialEq)]
pub struct ParamStatement {
    pub sql: String,
    pub params: Vec<Option<String>>,
}

/// A finished CSV file.
#[derive(Debug, PartialEq, Eq)]
pub struct Exported {
    pub rows: u64,
    pub bytes: u64,
    /// Set when the chosen file could not be replaced.
    pub other: Option<OtherName>,
}

/// What to tell the user: first what went wrong with the file, then with the
/// query.
fn file_error(file: CsvError, query: Option<DbError>) -> DbError {
    match (file, query) {
        (CsvError::Cancelled, None) => DbError::cancelled(),
        (CsvError::Cancelled, Some(query)) => query,
        (CsvError::Failed(file), None) => DbError::new(file),
        (CsvError::Failed(file), Some(query)) if query.is_cancelled() => DbError::new(file),
        (CsvError::Failed(file), Some(query)) => DbError {
            message: format!("{file}\n{}", query.message),
            ..query
        },
    }
}

pub enum DbClient {
    SqlServer(Box<mssql::Conn>),
    Postgres(pg::Conn),
    MySql(mysql::Conn),
}

impl DbClient {
    pub async fn connect(request: &ConnectRequest) -> DbResult<(DbClient, ServerInfo)> {
        let started = Instant::now();
        let work = async {
            match request.connection.engine {
                Engine::SqlServer => mssql::Conn::connect(request)
                    .await
                    .map(|(c, p)| (DbClient::SqlServer(Box::new(c)), p)),
                Engine::Postgres => pg::Conn::connect(request)
                    .await
                    .map(|(c, p)| (DbClient::Postgres(c), p)),
                Engine::MySql => mysql::Conn::connect(request)
                    .await
                    .map(|(c, p)| (DbClient::MySql(c), p)),
            }
        };

        let (client, product) = tokio::time::timeout(request.timeout, work).await.map_err(|_| {
            DbError::new(format!(
                "Timed out after {} s connecting to {}.",
                request.timeout.as_secs(),
                request.connection.address()
            ))
        })??;

        let info = ServerInfo {
            product,
            elapsed: started.elapsed(),
            database: request.database().to_owned(),
        };
        Ok((client, info))
    }

    pub fn engine(&self) -> Engine {
        match self {
            DbClient::SqlServer(_) => Engine::SqlServer,
            DbClient::Postgres(_) => Engine::Postgres,
            DbClient::MySql(_) => Engine::MySql,
        }
    }

    /// Runs a batch, streaming results into `sink`. Stops reading at the row
    /// cap or byte budget and stops the server-side query at once.
    pub async fn execute(
        &mut self,
        sql: &str,
        options: &ExecOptions,
        sink: Sink<'_>,
        cancel: &CancellationToken,
    ) -> DbResult<()> {
        match self {
            DbClient::SqlServer(c) => c.execute(sql, options, sink, cancel).await,
            DbClient::Postgres(c) => c.execute(sql, options, sink, cancel).await,
            DbClient::MySql(c) => c.execute(sql, options, sink, cancel).await,
        }
    }

    /// Runs one query and writes every row to `out`, whatever limits the
    /// session has. It undoes everything that the query may have changed in a
    /// transaction, and keeps the user's own transaction. An error also means
    /// that `out` has failed; `CsvOut::failure` tells the two apart.
    pub async fn export(&mut self, sql: &str, out: &mut CsvOut, cancel: &CancellationToken) -> DbResult<()> {
        match self {
            DbClient::SqlServer(c) => c.export(sql, out, cancel).await,
            DbClient::Postgres(c) => c.export(sql, out, cancel).await,
            DbClient::MySql(c) => c.export(sql, out, cancel).await,
        }
    }

    /// Asks how the server would run `sql`, without running it. Only for text
    /// that `guard::check_plan` accepts. Refused while a transaction is open,
    /// because a plan that fails can end it.
    pub async fn explain(&mut self, sql: &str, cancel: &CancellationToken) -> DbResult<Plan> {
        match self {
            DbClient::SqlServer(c) => c.explain(sql, cancel).await,
            DbClient::Postgres(c) => c.explain(sql, cancel).await,
            DbClient::MySql(c) => c.explain(sql, cancel).await,
        }
    }

    /// Runs one query and saves its rows as a CSV file, which appears only when
    /// it is complete. Returns what happened to the query and to the file.
    pub async fn export_to_file(
        &mut self,
        sql: &str,
        target: PathBuf,
        cancel: &CancellationToken,
        report: impl FnMut(Progress) + Send + 'static,
    ) -> (DbResult<()>, DbResult<Exported>) {
        let mut out = match CsvOut::open(target, cancel, report).await {
            Ok(out) => out,
            Err(error) => return (Ok(()), Err(file_error(error, None))),
        };

        match self.export(sql, &mut out, cancel).await {
            Ok(()) => {
                let saved = out.publish(cancel).await;
                let exported = saved.map(|(progress, other)| Exported {
                    rows: progress.rows,
                    bytes: progress.bytes,
                    other,
                });
                (Ok(()), exported.map_err(|error| file_error(error, None)))
            }
            Err(error) => {
                let discarded = out.discard().await;
                (Err(error.clone()), Err(file_error(discarded, Some(error))))
            }
        }
    }

    /// Another number means another connection, without the temporary tables
    /// and settings of the old one.
    pub fn connection_number(&self) -> u64 {
        match self {
            DbClient::SqlServer(c) => c.number(),
            DbClient::Postgres(c) => c.number(),
            DbClient::MySql(c) => c.number(),
        }
    }

    pub fn in_transaction(&self) -> bool {
        match self {
            DbClient::SqlServer(c) => c.in_transaction(),
            DbClient::Postgres(c) => c.in_transaction(),
            DbClient::MySql(c) => c.in_transaction(),
        }
    }

    /// True once after the client had to reopen its connection while a
    /// transaction was open (the server rolled it back).
    pub fn take_lost_transaction(&mut self) -> bool {
        match self {
            DbClient::SqlServer(c) => c.take_lost_transaction(),
            DbClient::Postgres(c) => c.take_lost_transaction(),
            DbClient::MySql(c) => c.take_lost_transaction(),
        }
    }

    pub fn is_closed(&self) -> bool {
        match self {
            DbClient::Postgres(c) => c.is_closed(),
            _ => false,
        }
    }

    pub async fn ping(&mut self) -> DbResult<()> {
        match self {
            DbClient::SqlServer(c) => c.ping().await,
            DbClient::Postgres(c) => c.ping().await,
            DbClient::MySql(c) => c.ping().await,
        }
    }

    pub async fn begin(&mut self) -> DbResult<()> {
        match self {
            DbClient::SqlServer(c) => c.begin().await,
            DbClient::Postgres(c) => c.begin().await,
            DbClient::MySql(c) => c.begin().await,
        }
    }

    pub async fn commit(&mut self) -> DbResult<()> {
        match self {
            DbClient::SqlServer(c) => c.commit().await,
            DbClient::Postgres(c) => c.commit().await,
            DbClient::MySql(c) => c.commit().await,
        }
    }

    pub async fn rollback(&mut self) -> DbResult<()> {
        match self {
            DbClient::SqlServer(c) => c.rollback().await,
            DbClient::Postgres(c) => c.rollback().await,
            DbClient::MySql(c) => c.rollback().await,
        }
    }

    pub async fn list_databases(&mut self) -> DbResult<Vec<String>> {
        match self {
            DbClient::SqlServer(c) => c.list_databases().await,
            DbClient::Postgres(c) => c.list_databases().await,
            DbClient::MySql(c) => c.list_databases().await,
        }
    }

    pub async fn list_schemas(&mut self) -> DbResult<Vec<String>> {
        match self {
            DbClient::SqlServer(c) => c.list_schemas().await,
            DbClient::Postgres(c) => c.list_schemas().await,
            DbClient::MySql(c) => c.list_schemas().await,
        }
    }

    pub async fn list_objects(&mut self, schema: &str) -> DbResult<Vec<DbObject>> {
        match self {
            DbClient::SqlServer(c) => c.list_objects(schema).await,
            DbClient::Postgres(c) => c.list_objects(schema).await,
            DbClient::MySql(c) => c.list_objects(schema).await,
        }
    }

    pub async fn list_columns(&mut self, schema: &str) -> DbResult<Vec<ColumnInfo>> {
        match self {
            DbClient::SqlServer(c) => c.list_columns(schema).await,
            DbClient::Postgres(c) => c.list_columns(schema).await,
            DbClient::MySql(c) => c.list_columns(schema).await,
        }
    }

    /// The indexes and foreign keys of one table. For the session of the tree:
    /// it must not have a transaction open.
    pub async fn table_detail(&mut self, schema: &str, table: &str) -> DbResult<TableDetail> {
        let detail = match self {
            DbClient::SqlServer(c) => c.table_detail(schema, table).await,
            DbClient::Postgres(c) => c.table_detail(schema, table).await,
            DbClient::MySql(c) => c.table_detail(schema, table).await,
        };
        let mut detail = detail.map_err(|error| explain_lock(self.engine(), error))?;
        detail
            .indexes
            .sort_by_cached_key(|index| (!index.primary_key, index.name.to_lowercase()));
        detail.foreign_keys.sort_by_cached_key(|key| key.name.to_lowercase());
        Ok(detail)
    }

    /// Procedures and functions, without those of PostgreSQL extensions.
    pub async fn list_routines(&mut self, schema: &str) -> DbResult<Vec<Routine>> {
        let routines = match self {
            DbClient::SqlServer(c) => c.list_routines(schema).await,
            DbClient::Postgres(c) => c.list_routines(schema).await,
            DbClient::MySql(c) => c.list_routines(schema).await,
        };
        let mut routines = routines.map_err(|error| explain_lock(self.engine(), error))?;
        routines.sort_by_cached_key(|routine| (routine.name.to_lowercase(), routine.arguments.clone()));
        Ok(routines)
    }

    /// The SQL that makes a table, view or routine again. For the session of
    /// the tree, like `table_detail`.
    pub async fn create_script(&mut self, schema: &str, object: &ScriptOf) -> DbResult<String> {
        let script = match self {
            DbClient::SqlServer(c) => c.create_script(schema, object).await,
            DbClient::Postgres(c) => c.create_script(schema, object).await,
            DbClient::MySql(c) => c.create_script(schema, object).await,
        };
        script.map_err(|error| explain_lock(self.engine(), error))
    }

    /// Runs statements in one transaction; returns rows affected per statement.
    /// Rolls back everything when one fails, or on a cancel.
    pub async fn apply(&mut self, statements: &[ParamStatement], cancel: &CancellationToken) -> DbResult<Vec<u64>> {
        if cancel.is_cancelled() {
            return Err(DbError::cancelled());
        }

        match self {
            DbClient::SqlServer(c) => c.apply(statements, cancel).await,
            DbClient::Postgres(c) => c.apply(statements, cancel).await,
            DbClient::MySql(c) => c.apply(statements, cancel).await,
        }
    }

    /// Runs a one-row, one-column query and returns the value uncut.
    pub async fn fetch_value(&mut self, statement: &ParamStatement) -> DbResult<Option<String>> {
        match self {
            DbClient::SqlServer(c) => c.fetch_value(statement).await,
            DbClient::Postgres(c) => c.fetch_value(statement).await,
            DbClient::MySql(c) => c.fetch_value(statement).await,
        }
    }

    pub async fn close(self) {
        match self {
            DbClient::SqlServer(c) => c.close().await,
            DbClient::Postgres(_) => {}
            DbClient::MySql(c) => c.close().await,
        }
    }
}

/// Refuses what does not start like a read, for a read-only connection. The
/// guard did that before; this is for what hides from it. The server refuses
/// writes only in the read-only transaction, and many commands can end that.
pub(crate) fn check_starts(engine: Engine, sql: &str) -> DbResult<()> {
    const READS: &[&str] = &[
        "SELECT", "WITH", "VALUES", "TABLE", "SHOW", "EXPLAIN", "DESCRIBE", "DESC",
    ];

    for range in crate::sqltext::split_statements(engine, sql) {
        let mut rest = strip_leading_comments(engine, &sql[range]);

        while let Some(inner) = rest.strip_prefix('(') {
            rest = strip_leading_comments(engine, inner);
        }

        let end = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());

        if !READS.iter().any(|word| rest[..end].eq_ignore_ascii_case(word)) {
            return Err(DbError::new(
                "Only statements that read can run on a read-only connection, so nothing was run.",
            ));
        }
    }

    Ok(())
}

/// Words after which the server's transaction state may differ from ours:
/// the engine then asks the server. Over-matching only costs a round trip.
pub(crate) fn mentions_transaction_control(engine: Engine, sql: &str) -> bool {
    match engine {
        Engine::SqlServer => sql
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|word| {
                ["TRAN", "TRANSACTION", "COMMIT", "ROLLBACK", "IMPLICIT_TRANSACTIONS"]
                    .iter()
                    .any(|w| word.eq_ignore_ascii_case(w))
            }),
        _ => crate::sqltext::split_statements(engine, sql)
            .into_iter()
            .any(|range| transaction_verb(engine, &sql[range]).is_some()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TxVerb {
    Begin,
    End,
    /// SAVEPOINT, RELEASE, ROLLBACK TO: inside a transaction.
    Other,
}

/// How a statement changes the transaction state (PostgreSQL).
pub(crate) fn transaction_verb(engine: Engine, statement: &str) -> Option<TxVerb> {
    let mut rest = statement;
    let mut word = || {
        // A comment can stand between any two words.
        rest = strip_leading_comments(engine, rest);
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        let (word, after) = rest.split_at(end);
        rest = after;
        (!word.is_empty()).then(|| word.to_ascii_uppercase())
    };
    let first = word()?;
    let second = word();

    match first.as_str() {
        "BEGIN" => Some(TxVerb::Begin),
        "START" if second.as_deref() == Some("TRANSACTION") => Some(TxVerb::Begin),
        "COMMIT" | "END" | "ABORT" => Some(TxVerb::End),
        "ROLLBACK" if second.as_deref() == Some("TO") => Some(TxVerb::Other),
        "ROLLBACK" => Some(TxVerb::End),
        "PREPARE" if second.as_deref() == Some("TRANSACTION") => Some(TxVerb::End),
        "SAVEPOINT" | "RELEASE" => Some(TxVerb::Other),
        _ => None,
    }
}

/// Cell edits address one row each by its key: any other count means the
/// key did not match as shown, and nothing must be kept.
pub(crate) fn check_one_row(index: usize, statement: &ParamStatement, count: u64) -> DbResult<()> {
    let verb = statement
        .sql
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();

    if (verb == "UPDATE" || verb == "DELETE") && count != 1 {
        return Err(DbError::new(format!(
            "Change {}: the {} matched {count} rows instead of 1, so nothing was changed. \
             Run the table again to see its current rows.",
            index + 1,
            verb.to_lowercase()
        )));
    }

    Ok(())
}

/// Collects rows of one result set into batches and enforces the limits.
pub(crate) struct Collector {
    batch: ResultTable,
    rows: usize,
    bytes: usize,
    row_cap: usize,
    byte_budget: usize,
    last_flush: Instant,
}

const BATCH_ROWS: usize = 2_000;
const BATCH_INTERVAL: Duration = Duration::from_millis(80);

impl Collector {
    /// `byte_budget` is what is left of the run's budget.
    pub fn start(sink: &mut Sink<'_>, columns: Vec<ColumnMeta>, row_cap: usize, byte_budget: usize) -> Self {
        sink(ExecEvent::ResultStarted {
            columns: columns.clone(),
        });

        Self {
            batch: ResultTable::new(columns),
            rows: 0,
            bytes: 0,
            row_cap,
            byte_budget,
            last_flush: Instant::now(),
        }
    }

    /// Adds a row. Returns `Some` when a limit is reached and reading must stop.
    pub fn push<I, S>(&mut self, sink: &mut Sink<'_>, values: I) -> Option<Capped>
    where
        I: IntoIterator<Item = Option<S>>,
        S: AsRef<str>,
    {
        // A row past the cap proves the result was cut; it is not kept.
        if self.rows >= self.row_cap {
            return Some(Capped::RowCap(self.row_cap));
        }

        if self.bytes >= self.byte_budget {
            return Some(Capped::ByteBudget);
        }

        let before = self.batch.text_bytes();
        self.batch.push_cells(values);
        self.bytes += self.batch.text_bytes() - before;
        self.rows += 1;

        if self.batch.row_count() >= BATCH_ROWS || self.last_flush.elapsed() >= BATCH_INTERVAL {
            self.flush(sink);
        }

        if self.bytes >= self.byte_budget {
            return Some(Capped::ByteBudget);
        }

        None
    }

    /// When rows are waiting, the moment they should be shown even if no
    /// more rows arrive (a slow query that trickles rows).
    pub fn flush_due(&self) -> Option<tokio::time::Instant> {
        (self.batch.row_count() > 0).then(|| tokio::time::Instant::from_std(self.last_flush + BATCH_INTERVAL))
    }

    pub fn flush(&mut self, sink: &mut Sink<'_>) {
        if self.batch.row_count() > 0 {
            let next = self.batch.empty_like();
            let full = std::mem::replace(&mut self.batch, next);
            sink(ExecEvent::Rows(full));
        }

        self.last_flush = Instant::now();
    }

    /// Ends the result set; returns the bytes it used of the budget.
    pub fn finish(mut self, sink: &mut Sink<'_>, capped: Option<Capped>) -> usize {
        self.flush(sink);
        sink(ExecEvent::ResultFinished {
            rows: self.rows,
            capped,
        });
        self.bytes
    }
}

/// Sleeps until `due`, or forever when nothing waits (for `select!`).
pub(crate) async fn sleep_until(due: Option<tokio::time::Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

/// The run's byte budget, shared by its result sets.
pub(crate) struct Budget {
    pub row_cap: usize,
    pub left: usize,
}

impl Budget {
    pub fn new(options: &ExecOptions) -> Self {
        Self {
            row_cap: options.row_cap,
            left: options.byte_budget,
        }
    }

    pub fn start(&self, sink: &mut Sink<'_>, columns: Vec<ColumnMeta>) -> Collector {
        Collector::start(sink, columns, self.row_cap, self.left)
    }

    pub fn finish(&mut self, collector: Collector, sink: &mut Sink<'_>, capped: Option<Capped>) {
        let used = collector.finish(sink, capped);
        self.left = self.left.saturating_sub(used);
    }

    pub fn spent(&self) -> bool {
        self.left == 0
    }
}

pub(crate) const BUDGET_SPENT: &str = "Stopped at the 40 MB memory limit: the statements after it did not run.";

/// Label for "N rows affected" lines: the verb and the table it changes,
/// such as "UPDATE dbo.dealers" or "INSERT INTO t"; for other statements the
/// first words ("CREATE TABLE t", "EXEC proc").
pub(crate) fn statement_label(engine: Engine, sql: &str) -> String {
    let mut words = strip_leading_comments(engine, sql).split_whitespace().peekable();
    let Some(first) = words.next() else {
        return String::new();
    };
    let verb = first.to_ascii_uppercase();
    let upper = |word: Option<&&str>| word.map(|w| w.to_ascii_uppercase()).unwrap_or_default();

    let mut label = match verb.as_str() {
        "UPDATE" | "INSERT" | "REPLACE" | "DELETE" | "MERGE" => {
            // Skip modifiers: TOP (n), LOW_PRIORITY, IGNORE, ONLY.
            loop {
                let next = upper(words.peek());

                if next == "TOP" {
                    words.next();
                    words.next();
                } else if next.starts_with("TOP(")
                    || ["LOW_PRIORITY", "IGNORE", "ONLY", "QUICK", "DELAYED"].contains(&next.as_str())
                {
                    words.next();
                } else {
                    break;
                }
            }

            let joiner = match verb.as_str() {
                "UPDATE" => None,
                "DELETE" => Some("FROM"),
                _ => Some("INTO"),
            };

            if let Some(joiner) = joiner
                && upper(words.peek()) == joiner
            {
                words.next();
            }

            let target = words.next().map(table_name).unwrap_or_default();

            match joiner {
                Some(joiner) => format!("{verb} {joiner} {target}"),
                None => format!("{verb} {target}"),
            }
        }
        "CREATE" | "ALTER" | "DROP" | "TRUNCATE" => {
            let mut parts = vec![verb.clone()];
            parts.extend(words.take(2).map(table_name));
            parts.join(" ")
        }
        _ => {
            let mut parts = vec![first.to_owned()];
            parts.extend(words.next().map(table_name));
            parts.join(" ")
        }
    };

    label = label.trim_end().to_owned();

    if label.chars().count() > 40 {
        label = label.chars().take(40).collect::<String>() + "…";
    }

    label
}

/// A name as written, without what follows it: `t(a, b)` gives `t`.
fn table_name(word: &str) -> String {
    word.split(['(', ';', ',']).next().unwrap_or(word).to_owned()
}

pub(crate) fn format_date(date: time::Date) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), u8::from(date.month()), date.day())
}

/// `HH:MM:SS` plus the fraction without trailing zeros.
pub(crate) fn format_time(time: time::Time) -> String {
    let mut text = format!("{:02}:{:02}:{:02}", time.hour(), time.minute(), time.second());
    let nanos = time.nanosecond();

    if nanos > 0 {
        let fraction = format!("{nanos:09}");
        text.push('.');
        text.push_str(fraction.trim_end_matches('0'));
    }

    text
}

/// A date and time in the form that SQL Server reads the same in every session.
/// It reads `2026-01-02 03:04:05` with the order of the login's language when
/// the column is `datetime` or `smalldatetime`. `None` for any other text.
pub(crate) fn fixed_date_order(value: &str) -> Option<String> {
    let shaped = |text: &str, shape: &str| {
        text.len() == shape.len()
            && text
                .bytes()
                .zip(shape.bytes())
                .all(|(b, s)| if s == b'0' { b.is_ascii_digit() } else { b == s })
    };
    let (date, time) = value.split_once(' ').unwrap_or((value, "00:00:00"));
    let (seconds, fraction) = time.split_once('.').map_or((time, None), |(s, f)| (s, Some(f)));
    let seconds = match seconds {
        _ if shaped(seconds, "00:00:00") => seconds.to_owned(),
        _ if shaped(seconds, "00:00") && fraction.is_none() => format!("{seconds}:00"),
        _ => return None,
    };

    if !shaped(date, "0000-00-00") || fraction.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }

    let fraction = fraction.map(|f| format!(".{f}")).unwrap_or_default();
    Some(format!("{date}T{seconds}{fraction}"))
}

pub(crate) fn format_datetime(date: time::Date, time: time::Time) -> String {
    format!("{} {}", format_date(date), format_time(time))
}

pub(crate) fn format_offset_datetime(value: time::OffsetDateTime) -> String {
    let offset = value.offset();
    let (hours, minutes, _) = offset.as_hms();
    let sign = if offset.is_negative() { '-' } else { '+' };
    format!(
        "{} {sign}{:02}:{:02}",
        format_datetime(value.date(), value.time()),
        hours.unsigned_abs(),
        minutes.unsigned_abs()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cannot_end_a_comment() {
        let names = ["a\r\nDROP TABLE x".to_owned(), "b\u{2028}c\u{85}d\u{b}e é".to_owned()];
        assert_eq!(left_out(&names), "-- Not in this script: a  DROP TABLE x, b c d e é\n");
        assert_eq!(left_out(&[]), "");
    }

    #[test]
    fn fixes_the_order_of_a_date() {
        for (value, fixed) in [
            ("2026-01-02 03:04:05.123", "2026-01-02T03:04:05.123"),
            ("2026-01-02 03:04:05", "2026-01-02T03:04:05"),
            ("2026-01-02 03:04", "2026-01-02T03:04:00"),
            ("2026-01-02", "2026-01-02T00:00:00"),
        ] {
            assert_eq!(fixed_date_order(value).as_deref(), Some(fixed));
        }

        // The user's own way to write a date stays as it is.
        for value in [
            "",
            "01/02/2026",
            "2026-1-2",
            "20260102",
            "2026-01-02 3:04",
            "2026-01-02 03:04:05 +02:00",
            "2026-01-02 03:04:05.",
            "2026-01-02 03:04.5",
            "2026-01-02 03:04:05.1 PM",
            "2026-01-02 ",
            "2026-01-0é",
        ] {
            assert_eq!(fixed_date_order(value), None, "{value}");
        }
    }

    #[tokio::test]
    async fn refused_connection_is_unreachable_for_each_engine() {
        // Keep a port reserved without listening so each TCP connection is refused.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();

        // Windows retries a refused connection for 2 s: check all at once.
        futures_util::future::join_all(Engine::ALL.map(async |engine| {
            let request = ConnectRequest {
                connection: Connection {
                    engine,
                    host: "127.0.0.1".into(),
                    port,
                    user: "test".into(),
                    ..Connection::default()
                },
                ca_path: None,
                password: Some("test".into()),
                database: None,
                timeout: Duration::from_secs(5),
            };
            match DbClient::connect(&request).await {
                Err(error) => assert!(error.unreachable, "{}: {error}", engine.label()),
                Ok(_) => panic!("{} unexpectedly reached a server", engine.label()),
            }
        }))
        .await;
    }

    #[test]
    fn formats_dates_and_times() {
        let date = time::macros::date!(2026 - 01 - 02);
        let time = time::macros::time!(03:04:05.120);
        assert_eq!(format_date(date), "2026-01-02");
        assert_eq!(format_time(time), "03:04:05.12");
        assert_eq!(format_time(time::macros::time!(23:59:00)), "23:59:00");
        let offset = time::macros::datetime!(2026-01-02 03:04:05 -05:30);
        assert_eq!(format_offset_datetime(offset), "2026-01-02 03:04:05 -05:30");
    }

    #[test]
    fn read_only_connections_take_only_reads() {
        for sql in [
            "select 1; -- note\nWITH a AS (SELECT 1) SELECT * FROM a;",
            "( /* note */ (SELECT 1)) UNION SELECT 2",
            "SHOW search_path; EXPLAIN SELECT 1; TABLE t; VALUES (1)",
        ] {
            assert!(check_starts(Engine::Postgres, sql).is_ok(), "{sql}");
            assert!(check_starts(Engine::MySql, sql).is_ok(), "{sql}");
        }

        for sql in [
            "SELECT 1; COMMIT",
            "SET autocommit = 1",
            "SELECT 1; /* note */ SET TRANSACTION READ WRITE",
            "XA START 'a'",
            "LOCK TABLES t WRITE",
            "CALL p()",
            "SELECTED",
            "/*!COMMIT*/",
        ] {
            assert!(check_starts(Engine::MySql, sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn finds_transaction_control() {
        assert!(mentions_transaction_control(
            Engine::SqlServer,
            "begin tran; update t set a = 1"
        ));
        assert!(!mentions_transaction_control(
            Engine::SqlServer,
            "IF 1 = 1 BEGIN SELECT 1 END"
        ));
        assert!(mentions_transaction_control(Engine::Postgres, "select 1;\nend"));
        assert!(mentions_transaction_control(
            Engine::Postgres,
            "/* outer /* nested */ note */ -- one more comment\nBEGIN"
        ));
        assert!(!mentions_transaction_control(
            Engine::Postgres,
            "select case when a then 1 end from t"
        ));
        assert_eq!(
            transaction_verb(Engine::Postgres, "rollback to savepoint x"),
            Some(TxVerb::Other)
        );
        assert_eq!(
            transaction_verb(Engine::Postgres, "START TRANSACTION READ ONLY"),
            Some(TxVerb::Begin)
        );
        assert_eq!(transaction_verb(Engine::Postgres, "rollback"), Some(TxVerb::End));
        assert_eq!(
            transaction_verb(Engine::Postgres, "START /* manual */ -- now\n TRANSACTION"),
            Some(TxVerb::Begin)
        );
        assert_eq!(
            transaction_verb(Engine::Postgres, "ROLLBACK/* only */TO SAVEPOINT x"),
            Some(TxVerb::Other)
        );
        assert_eq!(transaction_verb(Engine::Postgres, "starting"), None);
    }

    #[test]
    fn edits_must_hit_one_row() {
        let update = ParamStatement {
            sql: "UPDATE t SET a = $1 WHERE id = $2".into(),
            params: Vec::new(),
        };
        assert!(check_one_row(0, &update, 1).is_ok());
        assert!(check_one_row(0, &update, 0).is_err());
        let insert = ParamStatement {
            sql: "INSERT INTO t VALUES ($1)".into(),
            params: Vec::new(),
        };
        assert!(check_one_row(0, &insert, 0).is_ok());
    }

    #[test]
    fn labels_statements() {
        let label = |sql: &str| statement_label(Engine::SqlServer, sql);
        assert_eq!(label("UPDATE   dbo.dealers\n SET a = 1"), "UPDATE dbo.dealers");
        assert_eq!(label("update top (5) t set a = 1"), "UPDATE t");
        assert_eq!(label("insert into t(a, b) values (1, 2)"), "INSERT INTO t");
        assert_eq!(label("INSERT IGNORE INTO people VALUES (1)"), "INSERT INTO people");
        assert_eq!(label("DELETE FROM [dbo].[x] WHERE id = 1"), "DELETE FROM [dbo].[x]");
        assert_eq!(label("delete dbo.x where id = 1"), "DELETE FROM dbo.x");
        assert_eq!(label("MERGE INTO x USING y ON 1 = 1"), "MERGE INTO x");
        assert_eq!(label("-- note\nCREATE TABLE t (a int)"), "CREATE TABLE t");
        assert_eq!(label("EXEC proc @a = 1"), "EXEC proc");
        assert_eq!(
            label(&format!("UPDATE {} SET a = 1", "x".repeat(50))).chars().count(),
            41
        );
    }
}
