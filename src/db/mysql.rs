//! MySQL through mysql_async (text protocol for queries).

use std::borrow::Cow;
use std::collections::HashMap;
use std::time::Duration;

use mysql_async::consts::{ColumnFlags, ColumnType, StatusFlags};
use mysql_async::prelude::{FromValue, Queryable};
use mysql_async::{Conn as MyConn, Opts, OptsBuilder, Params, Row, SslOpts, Value};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{
    APPLICATION_NAME, Budget, CONNECT_TIMEOUT, ColumnInfo, ConnectRequest, DbError, DbObject, DbResult,
    EDITS_NOT_UNDONE, ExecEvent, ExecOptions, ForeignKey, IndexInfo, MAY_NOT_READ, NO_COLUMNS, NO_PLAN, OBJECT_GONE,
    OPEN_TRANSACTION, ObjectKind, ParamStatement, Routine, RoutineKind, ScriptOf, Sink, TABLE_GONE, TableDetail,
    check_one_row, comment_line, connection_number, is_unreachable_tcp_error, left_out, not_undone, own_savepoint,
    save_edits, settle, statement_label,
};
use crate::config::{Engine, RDS_BUNDLE_PEM, TlsMode};
use crate::csv_file::{Cell, CsvOut};
use crate::guard;
use crate::plan::{self, Plan};
use crate::result::{Capped, ColKind, ColumnMeta, binary_preview, cut_long};

const BINARY_CHARSET: u16 = 63;

/// How long a stopped query may take to end before the connection is
/// replaced.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Cancelled scripts get this long to end by a KILL QUERY.
const SCRIPT_PATIENCE: Duration = Duration::from_millis(300);
const STOP_AGAIN: Duration = Duration::from_millis(5);
const NO_SUCH_THREAD: u16 = 1094;

const ROW_CAP_STOPPED: &str = "Stopped collecting results at the row cap. Later statements may have executed.";
const MEMORY_CAP_STOPPED: &str =
    "Stopped collecting results at the 40 MB memory limit. Later statements may have executed.";

pub struct Conn {
    conn: Option<MyConn>,
    opts: Opts,
    in_transaction: bool,
    lost_transaction: bool,
    number: u64,
    is_mariadb: bool,
}

/// Stops the running query on the server after a cancel, and keeps waiting for
/// its answer: dropping a half-read reply puts the connection out of step.
struct Stopper {
    opts: Opts,
    connection_id: u32,
    kill: Option<Killer>,
    /// How long a script may go on before its connection is ended.
    patience: Option<Duration>,
    give_up: Option<Instant>,
}

impl Stopper {
    /// Stops the query on a cancel, and when the file fails unless that puts a
    /// transaction at risk. None means that the server did not answer in time.
    async fn wait<T>(
        &mut self,
        work: impl Future<Output = T>,
        in_transaction: bool,
        out: &mut CsvOut,
        cancel: &CancellationToken,
    ) -> Option<T> {
        tokio::pin!(work);

        loop {
            tokio::select! {
                biased;
                done = &mut work => return Some(done),
                _ = cancel.cancelled(), if self.kill.is_none() => self.stop(),
                _ = out.writer_failed(), if self.kill.is_none() => {
                    if !out.read_on(in_transaction) {
                        self.stop();
                    }
                }
                _ = super::sleep_until(self.give_up) => return None,
            }
        }
    }

    /// The same without a file.
    async fn wait_for<T>(&mut self, work: impl Future<Output = T>, cancel: &CancellationToken) -> Option<T> {
        tokio::pin!(work);

        loop {
            tokio::select! {
                biased;
                done = &mut work => return Some(done),
                _ = cancel.cancelled(), if self.kill.is_none() => self.stop(),
                _ = super::sleep_until(self.give_up) => return None,
            }
        }
    }

    fn stop(&mut self) {
        if self.kill.is_none() {
            self.kill = Some(spawn_kill(self.opts.clone(), self.connection_id, self.patience));
            self.give_up = Some(Instant::now() + STOP_TIMEOUT);
        }
    }
}

/// How the rows of an export, or a plan, ended.
enum End<T> {
    Finished(DbResult<T>),
    /// Rows may be left to read.
    Stopped,
    /// The server did not answer.
    OutOfStep,
}

/// How a value is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueKind {
    Text,
    Binary,
    Bit,
}

impl Conn {
    pub async fn connect(request: &ConnectRequest) -> DbResult<(Conn, String)> {
        let opts = build_opts(request);
        let conn = MyConn::new(opts.clone()).await.map_err(|e| {
            let unreachable = matches!(
                &e,
                mysql_async::Error::Io(mysql_async::IoError::Io(io)) if is_unreachable_tcp_error(io.kind())
            );
            DbError {
                unreachable,
                ..to_error(e)
            }
        })?;
        let mut me = Conn {
            conn: Some(conn),
            opts,
            in_transaction: false,
            lost_transaction: false,
            number: connection_number(),
            is_mariadb: false,
        };
        let version: Option<String> = me.conn()?.query_first("SELECT VERSION()").await.map_err(to_error)?;
        let version = version.unwrap_or_default();
        me.is_mariadb = version.to_ascii_lowercase().contains("mariadb");
        let product = if me.is_mariadb {
            format!("MariaDB {}", version.split('-').next().unwrap_or(&version))
        } else {
            format!("MySQL {}", version.split('-').next().unwrap_or(&version))
        };
        Ok((me, product))
    }

    fn conn(&mut self) -> DbResult<&mut MyConn> {
        self.conn.as_mut().ok_or_else(|| DbError::lost("Connection closed."))
    }

    async fn reconnect(&mut self) -> DbResult<()> {
        if let Some(old) = self.conn.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), old.disconnect()).await;
        }

        // The server rolls back what the old connection had open.
        self.lost_transaction |= self.in_transaction;
        self.in_transaction = false;
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, MyConn::new(self.opts.clone()))
            .await
            .map_err(|_| DbError::lost("Timed out while reconnecting."))?;
        self.conn = Some(conn.map_err(to_error)?);
        self.number = connection_number();
        Ok(())
    }

    pub async fn close(mut self) {
        if let Some(conn) = self.conn.take() {
            let _ = conn.disconnect().await;
        }
    }

    pub fn number(&self) -> u64 {
        self.number
    }

    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    pub fn take_lost_transaction(&mut self) -> bool {
        std::mem::take(&mut self.lost_transaction)
    }

    /// The server reports an open transaction in each OK packet. This also
    /// catches the implicit commit of DDL and a typed BEGIN or COMMIT.
    fn sync_transaction_state(&mut self) {
        if let Some(ok) = self.conn.as_ref().and_then(MyConn::last_ok_packet) {
            self.in_transaction = ok.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS);
        }
    }

    pub async fn ping(&mut self) -> DbResult<()> {
        self.conn()?.ping().await.map_err(to_error)
    }

    pub async fn begin(&mut self) -> DbResult<()> {
        self.simple("START TRANSACTION").await?;
        self.in_transaction = true;
        Ok(())
    }

    pub async fn commit(&mut self) -> DbResult<()> {
        self.simple("COMMIT").await?;
        self.in_transaction = false;
        Ok(())
    }

    pub async fn rollback(&mut self) -> DbResult<()> {
        self.simple("ROLLBACK").await?;
        self.in_transaction = false;
        Ok(())
    }

    pub async fn simple(&mut self, sql: &str) -> DbResult<()> {
        self.conn()?.query_drop(sql).await.map_err(to_error)
    }

    pub async fn execute(
        &mut self,
        sql: &str,
        options: &ExecOptions,
        mut sink: Sink<'_>,
        cancel: &CancellationToken,
    ) -> DbResult<()> {
        if options.read_only {
            super::check_starts(crate::config::Engine::MySql, sql)?;
            self.check_modes("Running this on a read-only connection", sql, cancel)
                .await?;
        } else if options.check_modes
            && let Some(reason) = self.odd_modes(sql, cancel).await?
        {
            return Err(DbError::unsure(&reason));
        }

        // Read-only connections: the server refuses writes inside this
        // transaction, also ones hidden in functions.
        if options.read_only {
            self.simple("START TRANSACTION READ ONLY").await?;
        }

        let outcome = self.run(sql, options, &mut sink, cancel).await;

        if options.read_only {
            if self.conn.is_some() {
                let end = if outcome.is_ok() { "COMMIT" } else { "ROLLBACK" };
                let ended = self.simple(end).await;

                if outcome.is_ok() {
                    ended?;
                }
            }
        } else {
            self.sync_transaction_state();
        }

        outcome
    }

    async fn run(
        &mut self,
        sql: &str,
        options: &ExecOptions,
        sink: &mut Sink<'_>,
        cancel: &CancellationToken,
    ) -> DbResult<()> {
        let mut stop_server_query = false;
        let mut out_of_step = false;
        let mut failure = None;
        let mut statement_index = 0;
        let ranges = crate::sqltext::split_statements(crate::config::Engine::MySql, sql);
        let mut budget = Budget::new(options);

        let mut stopper = self.stopper()?;

        // In a transaction, the connection is worth more: nothing commits there, so
        // a KILL QUERY works.
        if ranges.len() > 1 && !self.in_transaction {
            stopper.patience = Some(SCRIPT_PATIENCE);
        }

        {
            let conn = self.conn.as_mut().ok_or_else(|| DbError::lost("Connection closed."))?;

            // On cancel, KILL QUERY from a side connection and keep waiting for
            // the answer: dropping a half-read future would put this
            // connection out of step. If no answer comes in time, the
            // connection is replaced.
            let Some(started) = stopper.wait_for(conn.query_iter(sql), cancel).await else {
                return Err(stopped(self.end_connection().await));
            };

            let mut result = match started {
                Ok(result) => result,
                Err(_) if stopper.kill.is_some() => {
                    return Err(stopped(self.finish_stop(&mut stopper).await));
                }
                Err(error) => return Err(to_error(error)),
            };

            'sets: loop {
                let columns = result.columns().map(|c| c.to_vec()).unwrap_or_default();

                if columns.is_empty() {
                    let label = ranges
                        .get(statement_index)
                        .map(|r| statement_label(crate::config::Engine::MySql, &sql[r.clone()]))
                        .unwrap_or_else(|| "Statement".into());
                    let rows = result.affected_rows();

                    // Moving on waits for the next statement's result: an error
                    // here belongs to that statement.
                    let next = stopper.wait_for(result.next(), cancel).await;

                    // After a stop, the others that still finish are shown too.
                    if matches!(next, Some(Ok(_))) || stopper.kill.is_some() {
                        sink(ExecEvent::Affected { statement: label, rows });
                    }

                    match next {
                        None => {
                            out_of_step = true;
                            break 'sets;
                        }
                        Some(Err(_)) if stopper.kill.is_some() => break 'sets,
                        Some(Err(error)) => {
                            failure = Some(to_error(error));
                            statement_index += 1;
                            break 'sets;
                        }
                        Some(Ok(_)) => {}
                    }
                } else {
                    let metas: Vec<ColumnMeta> = columns.iter().map(column_meta).collect();
                    let kinds: Vec<ValueKind> = columns.iter().map(value_kind).collect();
                    let mut collector = budget.start(sink, metas);
                    let mut capped = None;

                    loop {
                        let row = {
                            let pending = result.next();
                            tokio::pin!(pending);

                            loop {
                                let due = collector.flush_due();
                                tokio::select! {
                                    biased;
                                    row = &mut pending => break Some(row),
                                    _ = cancel.cancelled(), if stopper.kill.is_none() => stopper.stop(),
                                    _ = super::sleep_until(stopper.give_up) => break None,
                                    _ = super::sleep_until(due) => collector.flush(sink),
                                }
                            }
                        };

                        let Some(row) = row else {
                            out_of_step = true;
                            break;
                        };

                        if stopper.kill.is_some() {
                            break;
                        }

                        match row {
                            Ok(Some(row)) => {
                                let cells = (0..row.len()).map(|i| {
                                    value_text(row.as_ref(i), kinds.get(i).copied().unwrap_or(ValueKind::Text), true)
                                });

                                if let Some(reason) = collector.push(sink, cells) {
                                    capped = Some(reason);
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(error) => {
                                let error = to_error(error);

                                // Past the last row, `next` reads the next
                                // statement's result; a killed query is this one.
                                if !error.message.contains("interrupted") {
                                    statement_index += 1;
                                }

                                failure = Some(error);
                                break;
                            }
                        }
                    }

                    budget.finish(collector, sink, capped);

                    if out_of_step {
                        break 'sets;
                    }

                    if let Some(capped) = capped {
                        // The server received the whole batch and may have run ahead.
                        if statement_index + 1 < ranges.len() {
                            let note = match capped {
                                Capped::RowCap(_) => ROW_CAP_STOPPED,
                                Capped::ByteBudget => MEMORY_CAP_STOPPED,
                            };
                            sink(ExecEvent::Message(note.into()));
                        }

                        stop_server_query = true;
                        break 'sets;
                    }

                    if stopper.kill.is_some() {
                        break 'sets;
                    }

                    if failure.is_some() {
                        break 'sets;
                    }
                }

                statement_index += 1;

                if result.is_empty() {
                    // The next statement's error is stored, not returned yet.
                    if let Err(error) = result.next().await {
                        failure = Some(to_error(error));
                    }

                    break;
                }
            }

            // Do not read the rest here: when stopping early, the server-side
            // query is stopped first (below).
            drop(result);
        }

        let interrupted = stopper.kill.is_some();

        let ended = if out_of_step {
            self.end_connection().await
        } else if stop_server_query || interrupted {
            self.finish_stop(&mut stopper).await
        } else {
            true
        };

        if interrupted {
            return Err(stopped(ended));
        }

        if !ended {
            sink(ExecEvent::Message(MAY_RUN_ON.into()));
        }

        if let Some(error) = &failure
            && error.lost
        {
            let _ = self.reconnect().await;
        }

        match failure {
            Some(mut error) => {
                // MySQL counts lines from the failing statement, and names no
                // line at all for most errors: point at that statement.
                if let Some(range) = ranges.get(statement_index) {
                    let first_line = crate::sqltext::line_of(sql, range.start);
                    error.line = Some(first_line + error.line.unwrap_or(1) - 1);
                }

                Err(error)
            }
            None => Ok(()),
        }
    }

    pub async fn export(&mut self, sql: &str, out: &mut CsvOut, cancel: &CancellationToken) -> DbResult<()> {
        const NO_LIMIT: u64 = u64::MAX;

        self.check_modes("An export", sql, cancel).await?;
        let autocommit = self.server_state(cancel).await?;

        let limit = async {
            // Its own LIMIT, because the session's can be 0.
            let query = "SELECT @@SESSION.sql_select_limit LIMIT 1";
            self.conn()?.query_first::<u64, _>(query).await.map_err(to_error)
        };
        let limit = settle(limit, cancel)
            .await?
            .ok_or_else(|| DbError::new("The server did not say how many rows it returns."))?;

        let mut scope: Vec<String> = Vec::new();
        let mut undo = Vec::new();

        if self.in_transaction {
            let savepoint = own_savepoint();
            scope.push(format!("SAVEPOINT {savepoint}"));
            undo.push(format!("ROLLBACK TO SAVEPOINT {savepoint}"));
            undo.push(format!("RELEASE SAVEPOINT {savepoint}"));
        } else {
            (scope, undo) = own_transaction(autocommit, true);
        }

        if limit != NO_LIMIT {
            scope.push(format!("SET SESSION sql_select_limit = {NO_LIMIT}"));
            undo.push(format!("SET SESSION sql_select_limit = {limit}"));
        }

        self.open_scope(&scope, cancel).await?;
        let number = self.number;
        let outcome = self.export_rows(sql, out, cancel).await;
        self.undo_scope(&undo, number, outcome, cancel).await
    }

    /// Asks the server whether a transaction is open, and returns whether
    /// `autocommit` is on.
    async fn server_state(&mut self, cancel: &CancellationToken) -> DbResult<bool> {
        settle(self.simple("DO 0"), cancel).await?;
        let status = self.conn()?.last_ok_packet().map(|ok| ok.status_flags());
        let status = status.ok_or_else(|| DbError::new("The server did not say whether a transaction is open."))?;
        self.in_transaction = status.contains(StatusFlags::SERVER_STATUS_IN_TRANS);
        Ok(status.contains(StatusFlags::SERVER_STATUS_AUTOCOMMIT))
    }

    async fn open_scope(&mut self, scope: &[String], cancel: &CancellationToken) -> DbResult<()> {
        for (index, sql) in scope.iter().enumerate() {
            // Half a scope cannot be undone, so the connection goes.
            settle(self.simple(sql), cancel).await.map_err(|error| DbError {
                lost: error.lost || index > 0,
                ..error
            })?;
        }

        Ok(())
    }

    /// Undoes a scope that was opened on the connection with this number.
    async fn undo_scope<T>(
        &mut self,
        undo: &[String],
        number: u64,
        outcome: DbResult<T>,
        cancel: &CancellationToken,
    ) -> DbResult<T> {
        // A new connection has nothing to undo.
        if self.number != number || self.conn.is_none() || outcome.as_ref().is_err_and(|e| e.lost) {
            return outcome;
        }

        for sql in undo {
            if let Err(error) = settle(self.simple(sql), cancel).await {
                let reason = "The connection was closed, because its settings could not be put back";
                return Err(not_undone(reason, &error, &outcome));
            }
        }

        outcome
    }

    /// Refuses `sql` if settings of the session make the server read it in another
    /// way than the guard did.
    async fn check_modes(&mut self, what: &str, sql: &str, cancel: &CancellationToken) -> DbResult<()> {
        match self.odd_modes(sql, cancel).await? {
            Some(reason) => Err(DbError::new(format!("{what} is not possible with {reason}"))),
            None => Ok(()),
        }
    }

    /// What in `sql` the server reads in another way than the guard did, and why.
    async fn odd_modes(&mut self, sql: &str, cancel: &CancellationToken) -> DbResult<Option<String>> {
        // In these modes a text can end before the place where the guard saw its
        // end, and what follows can be a call or a write.
        if sql.contains('\\') {
            let mode = settle(self.setting("sql_mode"), cancel).await?.unwrap_or_default();

            // The second one changes only what is between double quotes.
            let changes = |m: &&str| mode.contains(m) && (*m != "ANSI_QUOTES" || sql.contains('"'));

            if let Some(mode) = ["NO_BACKSLASH_ESCAPES", "ANSI_QUOTES"].into_iter().find(changes) {
                return Ok(Some(format!("a backslash while sql_mode has {mode}.")));
            }
        }

        // The server takes the bytes for other letters then, and a quote for a part
        // of one.
        if !sql.is_ascii() {
            let charset = settle(self.setting("character_set_client"), cancel).await?;
            let charset = charset.unwrap_or_default();

            if !charset.starts_with("utf8") {
                return Ok(Some(format!(
                    "letters outside ASCII while character_set_client is {charset}. DBFinch sends UTF-8."
                )));
            }
        }

        Ok(None)
    }

    pub async fn explain(&mut self, sql: &str, cancel: &CancellationToken) -> DbResult<Plan> {
        if self.is_mariadb {
            return Err(DbError::new("Query plans are not available for MariaDB yet."));
        }

        let autocommit = self.server_state(cancel).await?;

        if self.in_transaction {
            return Err(DbError::new(OPEN_TRANSACTION));
        }

        self.check_modes("A plan", sql, cancel).await?;

        // The server refuses the plan of a write in a read-only transaction.
        let (scope, mut undo) = own_transaction(autocommit, guard::is_query(Engine::MySql, sql));
        self.open_scope(&scope, cancel).await?;
        let number = self.number;
        let outcome = self.ask_plan(sql, &mut undo, cancel).await;
        self.undo_scope(&undo, number, outcome, cancel).await
    }

    /// A setting that it changes goes into `undo`.
    async fn ask_plan(&mut self, sql: &str, undo: &mut Vec<String>, cancel: &CancellationToken) -> DbResult<Plan> {
        if cancel.is_cancelled() {
            return Err(DbError::cancelled());
        }

        let tree = self.ask_explain("TREE", sql, cancel).await.map_err(|error| {
            if error.message.starts_with("ERROR 1791 ") {
                return DbError::new("Query plans need MySQL 8.0.18 or newer.");
            }

            // The guard lets no such function through, so it is in a view.
            if error.message.starts_with("ERROR 1792 ") && guard::is_query(Engine::MySql, sql) {
                let reason = "Without a transaction, DBFinch asks for the plan of a query read-only, and this query \
                              calls a function that writes.";
                return DbError::new(format!("{reason}\n{}", error.message));
            }

            error
        })?;

        // A plain UPDATE or DELETE has no tree.
        if plan::mysql_has_no_tree(&tree) {
            // Version 2, the default since MySQL 9.5, has no steps for it either.
            if settle(self.json_version(), cancel).await?.as_deref() == Some("2") {
                undo.push("SET SESSION explain_json_format_version = 2".to_owned());
                settle(self.simple("SET SESSION explain_json_format_version = 1"), cancel).await?;
            }

            let json = self.ask_explain("JSON", sql, cancel).await?;
            return Ok(plan::mysql_json(&json));
        }

        Ok(plan::mysql_tree(&tree))
    }

    /// The format of plans as JSON. Servers before 8.3 have only one.
    async fn json_version(&mut self) -> DbResult<Option<String>> {
        match self.setting("explain_json_format_version").await {
            Err(error) if error.message.starts_with("ERROR 1193 ") => Ok(None),
            version => version,
        }
    }

    async fn setting(&mut self, name: &str) -> DbResult<Option<String>> {
        // Without LIMIT, `sql_select_limit = 0` hides the row.
        let sql = format!("SELECT CAST(@@SESSION.{name} AS CHAR) LIMIT 1");
        let row: Option<Row> = self.conn()?.query_first(sql).await.map_err(to_error)?;
        row.map_or(Ok(None), |row| read(&row, 0))
    }

    async fn ask_explain(&mut self, format: &str, sql: &str, cancel: &CancellationToken) -> DbResult<String> {
        let mut stopper = self.stopper()?;
        let text = format!("EXPLAIN FORMAT={format} {sql}");
        let end = read_plan(self.conn()?, &text, &mut stopper, cancel).await;
        self.finish(end, stopper).await
    }

    fn stopper(&mut self) -> DbResult<Stopper> {
        Ok(Stopper {
            opts: self.opts.clone(),
            connection_id: self.conn()?.id(),
            kill: None,
            patience: None,
            give_up: None,
        })
    }

    /// Makes the connection usable again after a stop.
    async fn finish<T>(&mut self, end: End<T>, mut stopper: Stopper) -> DbResult<T> {
        let ended = match end {
            End::Finished(result) => return result,
            End::Stopped => self.finish_stop(&mut stopper).await,
            End::OutOfStep => self.end_connection().await,
        };
        Err(stopped(ended))
    }

    async fn export_rows(&mut self, sql: &str, out: &mut CsvOut, cancel: &CancellationToken) -> DbResult<()> {
        let mut stopper = self.stopper()?;
        let in_transaction = self.in_transaction;
        let end = read_export(self.conn()?, sql, in_transaction, out, &mut stopper, cancel).await;
        self.finish(end, stopper).await
    }

    /// Waits until the server has stopped, and makes the connection usable again.
    /// False if the server may still run it.
    async fn finish_stop(&mut self, stopper: &mut Stopper) -> bool {
        stopper.stop();
        let Some(Killer { task, done }) = stopper.kill.take() else {
            return self.end_connection().await;
        };
        let alive = match self.conn.as_mut() {
            Some(conn) => read_to_end(conn).await,
            None => false,
        };
        drop(done);

        match task.await {
            Ok(Killed::Connection) => {
                let _ = self.reconnect().await;
                return true;
            }
            // The last one can have come too late. It must hit this and not what the
            // user runs next.
            Ok(Killed::Query) if alive => {
                if let Some(conn) = self.conn.as_mut()
                    && read_to_end(conn).await
                {
                    return true;
                }
            }
            _ => {}
        }

        self.end_connection().await
    }

    /// Opens a new connection, because the server did not confirm a stop. It would
    /// run the rest of a script even after the old one is closed, so it is told to
    /// end it. False if it did not confirm that either.
    async fn end_connection(&mut self) -> bool {
        let ended = match self.conn.as_ref().map(|conn| conn.id()) {
            Some(id) => {
                let killer = spawn_kill(self.opts.clone(), id, Some(Duration::ZERO));
                matches!(killer.task.await, Ok(Killed::Connection))
            }
            None => true,
        };
        let _ = self.reconnect().await;
        ended
    }

    pub async fn list_databases(&mut self) -> DbResult<Vec<String>> {
        self.conn()?
            .query("SELECT schema_name FROM information_schema.schemata ORDER BY schema_name")
            .await
            .map_err(to_error)
    }

    /// In MySQL a schema is a database: the tree shows the current one.
    pub async fn list_schemas(&mut self) -> DbResult<Vec<String>> {
        let current: Option<Option<String>> = self.conn()?.query_first("SELECT DATABASE()").await.map_err(to_error)?;

        match current.flatten() {
            Some(db) => Ok(vec![db]),
            None => self.list_databases().await,
        }
    }

    pub async fn list_objects(&mut self, schema: &str) -> DbResult<Vec<DbObject>> {
        let rows: Vec<(String, String, Option<i64>)> = self
            .conn()?
            .exec(
                "SELECT table_name, table_type, table_rows FROM information_schema.tables \
                 WHERE table_schema = ? ORDER BY table_name",
                (schema,),
            )
            .await
            .map_err(to_error)?;

        Ok(rows
            .into_iter()
            .map(|(name, kind, rows)| {
                let view = kind.contains("VIEW");
                DbObject {
                    name,
                    kind: if view { ObjectKind::View } else { ObjectKind::Table },
                    row_estimate: if view { None } else { rows },
                }
            })
            .collect())
    }

    pub async fn list_columns(&mut self, schema: &str) -> DbResult<Vec<ColumnInfo>> {
        let rows: Vec<(String, String, String, String, String)> = self
            .conn()?
            .exec(
                "SELECT table_name, column_name, column_type, is_nullable, column_key \
                 FROM information_schema.columns WHERE table_schema = ? \
                 ORDER BY table_name, ordinal_position",
                (schema,),
            )
            .await
            .map_err(to_error)?;

        Ok(rows
            .into_iter()
            .map(|(table, name, type_name, nullable, key)| ColumnInfo {
                table,
                name,
                type_name,
                nullable: nullable == "YES",
                primary_key: key == "PRI",
            })
            .collect())
    }

    pub async fn table_detail(&mut self, schema: &str, table: &str) -> DbResult<TableDetail> {
        // Without this the server waits up to a year for an open ALTER.
        self.simple("SET SESSION lock_wait_timeout = 5").await?;
        let quote = |name| Engine::MySql.quote_ident(name);
        let conn = self.conn()?;

        // The columns differ between versions, so they are read by name.
        let rows: Vec<Row> = conn
            .query(format!("SHOW INDEX FROM {} FROM {}", quote(table), quote(schema)))
            .await
            .map_err(|error| match to_error(error) {
                error
                    if ["ERROR 1146 ", "ERROR 1049 "]
                        .iter()
                        .any(|code| error.message.starts_with(code)) =>
                {
                    DbError::new(TABLE_GONE)
                }
                error => error,
            })?;
        let mut detail = TableDetail::default();

        for row in &rows {
            let name = text(row, "Key_name")?;

            if detail.indexes.last().is_none_or(|index| index.name != name) {
                let method = text(row, "Index_type")?;
                let invisible = text(row, "Visible")? == "NO" || text(row, "Ignored")? == "YES";
                detail.indexes.push(IndexInfo {
                    unique: read::<i64>(row, "Non_unique")? == Some(0),
                    primary_key: name == "PRIMARY",
                    method: (method != "BTREE").then_some(method),
                    unused: invisible.then_some("invisible"),
                    name,
                    ..Default::default()
                });
            }

            let mut column = match read::<String>(row, "Column_name")? {
                Some(column) => column,
                None => text(row, "Expression")?,
            };

            if let Some(length) = read::<i64>(row, "Sub_part")? {
                column.push_str(&format!("({length})"));
            }

            if text(row, "Collation")? == "D" {
                column.push_str(" DESC");
            }

            if let Some(index) = detail.indexes.last_mut() {
                index.columns.push(column);
            }
        }

        let rows: Vec<Row> = conn
            .exec(
                "SELECT k.constraint_name, k.referenced_table_schema, k.referenced_table_name, k.column_name, \
                   k.referenced_column_name, r.delete_rule, r.update_rule \
                 FROM information_schema.key_column_usage k \
                 JOIN information_schema.referential_constraints r \
                   ON r.constraint_schema = k.constraint_schema AND r.table_name = k.table_name \
                   AND r.constraint_name = k.constraint_name \
                 WHERE k.table_schema = ? AND k.table_name = ? AND r.constraint_schema = ? \
                   AND k.referenced_table_name IS NOT NULL \
                 ORDER BY k.constraint_name, k.ordinal_position",
                (schema, table, schema),
            )
            .await
            .map_err(to_error)?;

        for row in &rows {
            let name = text(row, 0)?;

            if detail.foreign_keys.last().is_none_or(|key| key.name != name) {
                let rule = |column| Ok(Some(text(row, column)?.to_lowercase()).filter(|rule| rule != "no action"));
                detail.foreign_keys.push(ForeignKey {
                    name,
                    ref_schema: text(row, 1)?,
                    ref_table: text(row, 2)?,
                    on_delete: rule(5)?,
                    on_update: rule(6)?,
                    ..Default::default()
                });
            }

            if let Some(key) = detail.foreign_keys.last_mut() {
                key.columns.push(text(row, 3)?);
                key.ref_columns.push(text(row, 4)?);
            }
        }

        Ok(detail)
    }

    pub async fn list_routines(&mut self, schema: &str) -> DbResult<Vec<Routine>> {
        let conn = self.conn()?;
        let rows: Vec<Row> = conn
            .exec(
                "SELECT routine_name, routine_type FROM information_schema.routines \
                 WHERE routine_schema = ? AND routine_type IN ('PROCEDURE', 'FUNCTION')",
                (schema,),
            )
            .await
            .map_err(to_error)?;
        // GROUP_CONCAT would cut long lists.
        let parameters: Vec<Row> = conn
            .exec(
                "SELECT specific_name, routine_type, parameter_mode, parameter_name, dtd_identifier \
                 FROM information_schema.parameters WHERE specific_schema = ? AND ordinal_position > 0 \
                 ORDER BY specific_name, routine_type, ordinal_position",
                (schema,),
            )
            .await
            .map_err(to_error)?;
        let mut arguments: HashMap<(String, String), Vec<String>> = HashMap::new();

        for row in &parameters {
            // A function takes only `IN`, and may not say so.
            let mode = if text(row, 1)? == "PROCEDURE" {
                text(row, 2)?
            } else {
                String::new()
            };
            let words = [mode, text(row, 3)?, text(row, 4)?];
            let words: Vec<&str> = words.iter().map(String::as_str).filter(|w| !w.is_empty()).collect();
            arguments
                .entry((text(row, 0)?, text(row, 1)?))
                .or_default()
                .push(words.join(" "));
        }

        rows.iter()
            .map(|row| {
                let (name, kind) = (text(row, 0)?, text(row, 1)?);
                let key = (name, kind);
                let arguments = arguments.remove(&key).unwrap_or_default().join(", ");
                Ok(Routine {
                    arguments,
                    kind: if key.1 == "PROCEDURE" {
                        RoutineKind::Procedure
                    } else {
                        RoutineKind::Function
                    },
                    name: key.0,
                    id: None,
                })
            })
            .collect()
    }

    pub async fn create_script(&mut self, schema: &str, object: &ScriptOf) -> DbResult<String> {
        self.simple("SET SESSION lock_wait_timeout = 5").await?;
        let (kind, column) = match object {
            ScriptOf::Table(_) => ("TABLE", "Create Table"),
            ScriptOf::View(_) => ("VIEW", "Create View"),
            ScriptOf::Routine(routine) => match routine.kind {
                RoutineKind::Procedure => ("PROCEDURE", "Create Procedure"),
                RoutineKind::Function => ("FUNCTION", "Create Function"),
            },
        };
        let quote = |name| Engine::MySql.quote_ident(name);
        let row: Option<Row> = self
            .conn()?
            .query_first(format!("SHOW CREATE {kind} {}.{}", quote(schema), quote(object.name())))
            .await
            .map_err(|error| {
                let error = to_error(error);
                let is = |codes: &[&str]| {
                    codes
                        .iter()
                        .any(|code| error.message.starts_with(&format!("ERROR {code} ")))
                };

                if is(&["1142", "1370"]) {
                    DbError::new(MAY_NOT_READ)
                } else if is(&["1146", "1049", "1305"]) {
                    DbError::new(OBJECT_GONE)
                } else {
                    error
                }
            })?;
        let row = row.ok_or_else(|| DbError::new(OBJECT_GONE))?;

        let Some(script) = read::<String>(&row, column)? else {
            return Err(DbError::new(MAY_NOT_READ));
        };

        match object {
            // The body of a routine has its own `;`.
            ScriptOf::Routine(_) => {
                let mode = text(&row, "sql_mode")?;
                let current: Option<String> = self
                    .conn()?
                    .query_first("SELECT @@SESSION.sql_mode")
                    .await
                    .map_err(to_error)?;
                let note = if current.as_deref() == Some(mode.as_str()) {
                    String::new()
                } else {
                    comment_line(&format!(
                        "Made with sql_mode '{mode}'. Set it again before you run this."
                    ))
                };
                Ok(format!("{note}{script}\n"))
            }
            ScriptOf::View(_) => Ok(format!("{script};\n")),
            ScriptOf::Table(name) => {
                let triggers: Vec<String> = self
                    .conn()?
                    .exec(
                        "SELECT CONCAT('trigger ', trigger_name) FROM information_schema.triggers \
                         WHERE event_object_schema = ? AND event_object_table = ? ORDER BY trigger_name",
                        (schema, name),
                    )
                    .await
                    .map_err(to_error)?;
                Ok(format!("{}{script};\n", left_out(&triggers)))
            }
        }
    }

    pub async fn apply(&mut self, statements: &[ParamStatement], cancel: &CancellationToken) -> DbResult<Vec<u64>> {
        // Inside the user's transaction, a savepoint undoes just this set.
        let own_transaction = !self.in_transaction;
        let number = self.number;
        let (open, undo): (&str, &[&str]) = if own_transaction {
            ("START TRANSACTION", &["ROLLBACK"])
        } else {
            (
                "SAVEPOINT jbdb_apply",
                &["ROLLBACK TO SAVEPOINT jbdb_apply", "RELEASE SAVEPOINT jbdb_apply"],
            )
        };

        settle(self.simple(open), cancel).await?;
        let mut outcome = self.apply_all(statements, cancel).await;

        if outcome.is_ok() {
            let saved = if own_transaction {
                save_edits(self.simple("COMMIT"), cancel).await
            } else {
                settle(self.simple("RELEASE SAVEPOINT jbdb_apply"), cancel).await
            };

            if let Err(error) = saved {
                outcome = Err(error);
            }
        }

        // A new connection has nothing to undo.
        if outcome.is_ok() || self.number != number || self.conn.is_none() || outcome.as_ref().is_err_and(|e| e.lost) {
            return outcome;
        }

        for sql in undo {
            if let Err(error) = settle(self.simple(sql), cancel).await {
                // A deadlock ends the whole transaction, and its savepoints with it.
                if !own_transaction && !error.lost {
                    break;
                }

                return Err(not_undone(EDITS_NOT_UNDONE, &error, &outcome));
            }
        }

        outcome
    }

    async fn apply_all(&mut self, statements: &[ParamStatement], cancel: &CancellationToken) -> DbResult<Vec<u64>> {
        let mut counts = Vec::with_capacity(statements.len());

        for (index, statement) in statements.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(DbError::cancelled());
            }

            let mut stopper = self.stopper()?;
            let conn = self.conn()?;
            let done = stopper
                .wait_for(conn.exec_drop(statement.sql.as_str(), params(statement)), cancel)
                .await;
            let end = match done {
                None => End::OutOfStep,
                Some(_) if stopper.kill.is_some() => End::Stopped,
                Some(Ok(())) => End::Finished(Ok(conn.affected_rows())),
                Some(Err(error)) => End::Finished(Err(to_error(error))),
            };
            let count = self.finish(end, stopper).await?;
            check_one_row(index, statement, count)?;
            counts.push(count);
        }

        Ok(counts)
    }

    pub async fn fetch_value(&mut self, statement: &ParamStatement) -> DbResult<Option<String>> {
        let row: Option<Row> = self
            .conn()?
            .exec_first(statement.sql.as_str(), params(statement))
            .await
            .map_err(to_error)?;

        Ok(row.and_then(|row| {
            let kind = row.columns_ref().first().map(value_kind).unwrap_or(ValueKind::Text);
            value_text(row.as_ref(0), kind, false).map(Cow::into_owned)
        }))
    }
}

/// `None` for NULL, and for a column that this server does not have. The other
/// ways to read a value panic on one of another type, and a panic ends the app.
fn read<T: FromValue>(row: &Row, column: impl mysql_async::prelude::ColumnIndex) -> DbResult<Option<T>> {
    row.get_opt::<Option<T>, _>(column).map_or(Ok(None), |value| {
        value.map_err(|error| DbError::new(format!("The server gave an unexpected value: {error}")))
    })
}

/// Empty for NULL.
fn text(row: &Row, column: impl mysql_async::prelude::ColumnIndex) -> DbResult<String> {
    Ok(read(row, column)?.unwrap_or_default())
}

/// The commands that put a query in a transaction of its own, and those that
/// undo that. The query opens the transaction itself: START TRANSACTION would
/// release the user's LOCK TABLES.
fn own_transaction(autocommit: bool, read_only: bool) -> (Vec<String>, Vec<String>) {
    let mut scope = Vec::new();
    // `completion_type` can add a CHAIN or RELEASE to a plain ROLLBACK.
    let mut undo = vec!["ROLLBACK AND NO CHAIN NO RELEASE".to_owned()];

    if autocommit {
        scope.push("SET SESSION autocommit = 0".to_owned());
        undo.push("SET SESSION autocommit = 1".to_owned());
    }

    if read_only {
        scope.push("SET TRANSACTION READ ONLY".to_owned());
    }

    (scope, undo)
}

/// Prepares `text`, an EXPLAIN, and returns its only value. The server prepares
/// one statement, never two.
async fn read_plan(conn: &mut MyConn, text: &str, stopper: &mut Stopper, cancel: &CancellationToken) -> End<String> {
    /// The answer, unless the request was stopped or failed.
    macro_rules! answer {
        ($work:expr) => {
            match stopper.wait_for($work, cancel).await {
                None => return End::OutOfStep,
                Some(_) if stopper.kill.is_some() => return End::Stopped,
                Some(Err(error)) => return End::Finished(Err(to_error(error))),
                Some(Ok(done)) => done,
            }
        };
    }

    if cancel.is_cancelled() {
        return End::Finished(Err(DbError::cancelled()));
    }

    let statement = answer!(conn.prep(text));

    // The driver would close the connection over a missing value.
    let rows: Vec<Row> = if statement.num_params() == 0 {
        answer!(conn.exec(&statement, ()))
    } else {
        Vec::new()
    };
    let has_values = statement.num_params() > 0;
    answer!(async { conn.close(statement).await });

    End::Finished(match rows.as_slice() {
        _ if has_values => Err(DbError::new("Replace ? with a value first.")),
        [row] => read::<String>(row, 0).and_then(|answer| answer.ok_or_else(|| DbError::new(NO_PLAN))),
        _ => Err(DbError::new(NO_PLAN)),
    })
}

async fn read_export(
    conn: &mut MyConn,
    sql: &str,
    in_transaction: bool,
    out: &mut CsvOut,
    stopper: &mut Stopper,
    cancel: &CancellationToken,
) -> End<()> {
    /// The answer, unless the query was stopped or failed.
    macro_rules! answer {
        ($work:expr) => {
            match stopper.wait($work, in_transaction, out, cancel).await {
                None => return End::OutOfStep,
                Some(_) if stopper.kill.is_some() => return End::Stopped,
                Some(Err(error)) => return End::Finished(Err(to_error(error))),
                Some(Ok(done)) => done,
            }
        };
    }

    if cancel.is_cancelled() {
        return End::Finished(Err(DbError::cancelled()));
    }

    // The server prepares only a single statement, whatever `sql_mode` says
    // about quotes. Its rows then come as text, like those of a normal run.
    let statement = answer!(conn.prep(sql));
    answer!(async { conn.close(statement).await });
    let mut result = answer!(conn.query_iter(sql));

    let columns = result.columns().map(|c| c.to_vec()).unwrap_or_default();
    let kinds: Vec<ValueKind> = columns.iter().map(value_kind).collect();

    if columns.is_empty() {
        drop(result);
        return End::Finished(Err(DbError::new(NO_COLUMNS)));
    }

    let names: Result<Vec<&str>, usize> = (1..)
        .zip(&columns)
        .map(|(number, column)| std::str::from_utf8(column.name_ref()).map_err(|_| number))
        .collect();

    match names {
        Ok(names) => out.start(names),
        Err(number) => {
            out.fail(format!("The name of column {number} is not UTF-8."));

            if !out.read_on(in_transaction) {
                return End::Stopped;
            }
        }
    }

    while let Some(row) = answer!(result.next()) {
        // Rows that are always ready would hide a cancel from `wait`.
        if cancel.is_cancelled() {
            return End::Stopped;
        }

        if out.failure().is_some() {
            continue;
        }

        let written = out.row(cancel, |i| full_text(row.as_ref(i), kinds[i])).await;

        if written.is_err() && !out.read_on(in_transaction) {
            return End::Stopped;
        }
    }

    End::Finished(match out.failure() {
        Some(_) => Err(DbError::cancelled()),
        None => Ok(()),
    })
}

/// Text of a value for a file, uncut.
fn full_text(value: Option<&Value>, kind: ValueKind) -> Result<Option<Cell<'_>>, String> {
    match (value, kind) {
        (Some(Value::Bytes(bytes)), ValueKind::Binary) => Ok(Some(Cell::Bytes(bytes))),
        (Some(Value::Bytes(bytes)), ValueKind::Text) => std::str::from_utf8(bytes)
            .map(|text| Some(text.into()))
            .map_err(|_| "this text is not UTF-8.".to_owned()),
        _ => Ok(value_text(value, kind, false).map(Cell::Text)),
    }
}

fn params(statement: &ParamStatement) -> Params {
    if statement.params.is_empty() {
        return Params::Empty;
    }

    Params::Positional(
        statement
            .params
            .iter()
            .map(|p| match p {
                Some(text) => Value::Bytes(text.as_bytes().to_vec()),
                None => Value::NULL,
            })
            .collect(),
    )
}

fn build_opts(request: &ConnectRequest) -> Opts {
    let connection = &request.connection;
    let database = request.database();
    let mut builder = OptsBuilder::default()
        .ip_or_hostname(connection.host_name().to_owned())
        .tcp_port(connection.port)
        .user(Some(connection.user.clone()))
        .pass(request.password.clone())
        .prefer_socket(false)
        .stmt_cache_size(16usize)
        // "Rows affected" counts matched rows, as on the other engines.
        .client_found_rows(true)
        .connect_attributes(std::collections::HashMap::from([(
            "program_name".to_owned(),
            APPLICATION_NAME.to_owned(),
        )]));

    if !database.is_empty() {
        builder = builder.db_name(Some(database.to_owned()));
    }

    if connection.tls.mode == TlsMode::Verify {
        let mut ssl = SslOpts::default();

        if connection.tls.trust_server_cert {
            ssl = ssl
                .with_danger_accept_invalid_certs(true)
                .with_danger_skip_domain_validation(true);
        }

        if connection.tls.ca_file.trim().eq_ignore_ascii_case("rds") {
            ssl = ssl.with_root_certs(vec![RDS_BUNDLE_PEM.as_bytes().into()]);
        } else if let Some(path) = &request.ca_path {
            ssl = ssl.with_root_certs(vec![path.clone().into()]);
        }

        if !connection.tls.cert_hostname.trim().is_empty() {
            ssl = ssl.with_danger_tls_hostname_override(Some(connection.tls.cert_hostname.trim().to_owned()));
        }

        builder = builder.ssl_opts(Some(ssl));
    }

    Opts::from(builder)
}

fn is_binary(column: &mysql_async::Column) -> bool {
    let binary_type = matches!(
        column.column_type(),
        ColumnType::MYSQL_TYPE_BLOB
            | ColumnType::MYSQL_TYPE_TINY_BLOB
            | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
            | ColumnType::MYSQL_TYPE_LONG_BLOB
            | ColumnType::MYSQL_TYPE_STRING
            | ColumnType::MYSQL_TYPE_VAR_STRING
            | ColumnType::MYSQL_TYPE_GEOMETRY
            | ColumnType::MYSQL_TYPE_BIT
    );
    binary_type && column.character_set() == BINARY_CHARSET && column.column_type() != ColumnType::MYSQL_TYPE_BIT
}

fn value_kind(column: &mysql_async::Column) -> ValueKind {
    if column.column_type() == ColumnType::MYSQL_TYPE_BIT {
        ValueKind::Bit
    } else if is_binary(column) {
        ValueKind::Binary
    } else {
        ValueKind::Text
    }
}

fn column_meta(column: &mysql_async::Column) -> ColumnMeta {
    use ColumnType::*;

    let ty = column.column_type();
    let unsigned = column.flags().contains(ColumnFlags::UNSIGNED_FLAG);
    let (name, kind) = match ty {
        MYSQL_TYPE_TINY => ("tinyint", ColKind::Number),
        MYSQL_TYPE_SHORT => ("smallint", ColKind::Number),
        MYSQL_TYPE_INT24 => ("mediumint", ColKind::Number),
        MYSQL_TYPE_LONG => ("int", ColKind::Number),
        MYSQL_TYPE_LONGLONG => ("bigint", ColKind::Number),
        MYSQL_TYPE_FLOAT => ("float", ColKind::Number),
        MYSQL_TYPE_DOUBLE => ("double", ColKind::Number),
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => ("decimal", ColKind::Number),
        MYSQL_TYPE_YEAR => ("year", ColKind::Number),
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => ("date", ColKind::DateTime),
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => ("time", ColKind::DateTime),
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => ("datetime", ColKind::DateTime),
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => ("timestamp", ColKind::DateTime),
        MYSQL_TYPE_JSON => ("json", ColKind::Json),
        MYSQL_TYPE_BIT => ("bit", ColKind::Number),
        MYSQL_TYPE_ENUM => ("enum", ColKind::Text),
        MYSQL_TYPE_SET => ("set", ColKind::Text),
        MYSQL_TYPE_GEOMETRY => ("geometry", ColKind::Binary),
        MYSQL_TYPE_NULL => ("null", ColKind::Other),
        MYSQL_TYPE_BLOB | MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB => {
            if is_binary(column) {
                ("blob", ColKind::Binary)
            } else {
                ("text", ColKind::Text)
            }
        }
        MYSQL_TYPE_STRING => {
            if is_binary(column) {
                ("binary", ColKind::Binary)
            } else {
                ("char", ColKind::Text)
            }
        }
        _ => {
            if is_binary(column) {
                ("varbinary", ColKind::Binary)
            } else {
                ("varchar", ColKind::Text)
            }
        }
    };

    let type_name = if unsigned && kind == ColKind::Number {
        format!("{name} unsigned")
    } else {
        name.to_owned()
    };

    ColumnMeta {
        name: column.name_str().into_owned(),
        type_name,
        kind,
    }
}

/// Display text for a value. `cut` limits long text to 4 KB.
pub fn value_text(value: Option<&Value>, kind: ValueKind, cut: bool) -> Option<Cow<'_, str>> {
    let value = value?;

    match value {
        Value::NULL => None,
        Value::Bytes(bytes) => match kind {
            ValueKind::Binary => Some(Cow::Owned(binary_preview(bytes))),
            // BIT(n) arrives as big-endian bytes.
            ValueKind::Bit => Some(Cow::Owned(
                bytes
                    .iter()
                    .fold(0u64, |number, byte| (number << 8) | u64::from(*byte))
                    .to_string(),
            )),
            ValueKind::Text => Some(match String::from_utf8_lossy(bytes) {
                Cow::Borrowed(text) if cut => cut_long(text),
                Cow::Owned(text) if cut => Cow::Owned(cut_long(&text).into_owned()),
                text => text,
            }),
        },
        Value::Int(v) => Some(Cow::Owned(v.to_string())),
        Value::UInt(v) => Some(Cow::Owned(v.to_string())),
        Value::Float(v) => Some(Cow::Owned(v.to_string())),
        Value::Double(v) => Some(Cow::Owned(v.to_string())),
        Value::Date(year, month, day, hour, minute, second, micros) => {
            let mut text = format!("{year:04}-{month:02}-{day:02}");

            if (*hour, *minute, *second, *micros) != (0, 0, 0, 0) {
                text.push_str(&format!(" {hour:02}:{minute:02}:{second:02}"));

                if *micros > 0 {
                    text.push_str(format!(".{micros:06}").trim_end_matches('0'));
                }
            }

            Some(Cow::Owned(text))
        }
        Value::Time(negative, days, hours, minutes, seconds, micros) => {
            let total_hours = *days * 24 + u32::from(*hours);
            let sign = if *negative { "-" } else { "" };
            let mut text = format!("{sign}{total_hours:02}:{minutes:02}:{seconds:02}");

            if *micros > 0 {
                text.push_str(format!(".{micros:06}").trim_end_matches('0'));
            }

            Some(Cow::Owned(text))
        }
    }
}

/// `KILL QUERY` from a second connection. Returns whether it was sent.
struct Killer {
    task: tokio::task::JoinHandle<Killed>,
    /// Dropped when nothing is left to stop.
    done: DropGuard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Killed {
    Query,
    Connection,
    /// The server did not take it.
    No,
}

const MAY_RUN_ON: &str = "The server did not confirm that it stopped, so the rest of the statements may still run.";

/// What a cancelled run reports.
fn stopped(confirmed: bool) -> DbError {
    if confirmed {
        DbError::cancelled()
    } else {
        DbError::new(MAY_RUN_ON)
    }
}

/// Stops what runs on a connection, and tries again until it is told that the end
/// was read: MySQL forgets a KILL QUERY that comes while a statement commits or
/// sleeps, and goes on with the rest of the script. It does not forget the end of
/// the connection, so that comes after `patience`.
fn spawn_kill(opts: Opts, id: u32, patience: Option<Duration>) -> Killer {
    let done = CancellationToken::new();
    let read = done.clone();

    let task = tokio::spawn(async move {
        let Ok(Ok(mut side)) = tokio::time::timeout(STOP_TIMEOUT, MyConn::new(opts)).await else {
            return Killed::No;
        };
        let started = Instant::now();

        // A kill that was sent is always waited for, so that it cannot hit what
        // the user runs next.
        let killed = loop {
            let last = patience.is_some_and(|patience| started.elapsed() >= patience);
            let what = if last { "CONNECTION" } else { "QUERY" };
            let kill = side.query_drop(format!("KILL {what} {id}"));

            match tokio::time::timeout(STOP_TIMEOUT, kill).await {
                Ok(Ok(())) if last => break Killed::Connection,
                Ok(Ok(())) => {}
                // It is gone already.
                Ok(Err(mysql_async::Error::Server(error))) if error.code == NO_SUCH_THREAD => {
                    break Killed::Connection;
                }
                _ => break Killed::No,
            }

            if tokio::time::timeout(STOP_AGAIN, read.cancelled()).await.is_ok() {
                break Killed::Query;
            }
        };

        let _ = tokio::time::timeout(STOP_TIMEOUT, side.disconnect()).await;
        killed
    });

    Killer {
        task,
        done: done.drop_guard(),
    }
}

async fn read_to_end(conn: &mut MyConn) -> bool {
    let read = async {
        // The stopped query ends with an error; read up to it.
        let _ = conn.query_drop("DO 0").await;
        conn.ping().await
    };
    matches!(tokio::time::timeout(STOP_TIMEOUT, read).await, Ok(Ok(())))
}

pub(crate) fn to_error(error: mysql_async::Error) -> DbError {
    match error {
        mysql_async::Error::Server(server) => {
            let line = server
                .message
                .split("at line ")
                .nth(1)
                .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|n| n.parse().ok());
            DbError {
                message: format!("ERROR {} ({}): {}", server.code, server.state, server.message),
                line,
                lost: false,
                unreachable: false,
            }
        }
        mysql_async::Error::Io(io) => DbError::lost(format!("Connection lost: {io}")),
        mysql_async::Error::Driver(driver) => {
            let text = driver.to_string();
            let lost = text.to_ascii_lowercase().contains("closed");
            DbError {
                message: text,
                line: None,
                lost,
                unreachable: false,
            }
        }
        other => DbError::new(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_values() {
        assert_eq!(value_text(Some(&Value::NULL), ValueKind::Text, true), None);
        assert_eq!(
            value_text(Some(&Value::Bytes(vec![])), ValueKind::Text, true).as_deref(),
            Some("")
        );
        assert_eq!(
            value_text(Some(&Value::Bytes(vec![0xff, 0x00])), ValueKind::Binary, true).as_deref(),
            Some("0xFF00")
        );
        assert_eq!(
            value_text(Some(&Value::Date(2026, 1, 2, 3, 4, 5, 120_000)), ValueKind::Text, true).as_deref(),
            Some("2026-01-02 03:04:05.12")
        );
        assert_eq!(
            value_text(Some(&Value::Date(2026, 1, 2, 0, 0, 0, 0)), ValueKind::Text, true).as_deref(),
            Some("2026-01-02")
        );
        assert_eq!(
            value_text(Some(&Value::Time(true, 1, 2, 3, 4, 0)), ValueKind::Text, true).as_deref(),
            Some("-26:03:04")
        );
        assert_eq!(
            value_text(Some(&Value::Bytes("12.50".into())), ValueKind::Text, true).as_deref(),
            Some("12.50")
        );
        let long = Value::Bytes(vec![b'a'; 5000]);
        assert!(
            value_text(Some(&long), ValueKind::Text, true)
                .unwrap()
                .ends_with(crate::result::CUT_MARK)
        );
        assert_eq!(value_text(Some(&long), ValueKind::Text, false).unwrap().len(), 5000);
        assert_eq!(
            value_text(Some(&Value::Bytes(vec![1])), ValueKind::Bit, true).as_deref(),
            Some("1")
        );
        assert_eq!(
            value_text(Some(&Value::Bytes(vec![1, 2])), ValueKind::Bit, true).as_deref(),
            Some("258")
        );
    }
}
