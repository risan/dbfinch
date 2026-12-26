//! SQL Server through tiberius.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::TryStreamExt;
use sqlparser::ast::{SetExpr, Statement};
use sqlparser::parser::Parser;
use tiberius::{AuthMethod, Client, ColumnData, ColumnType, Config, EncryptionLevel, FromSql, QueryItem, ToSql};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;

use super::mssql_messages::MessageCapture;
use super::script::{self, CatalogRow, SqlServerTable};
use super::{
    APPLICATION_NAME, BUDGET_SPENT, Budget, Collector, ColumnInfo, ConnectRequest, DbError, DbObject, DbResult,
    EDITS_NOT_UNDONE, ExecEvent, ExecOptions, ForeignKey, IndexInfo, MAY_NOT_READ, NO_COLUMNS, NO_PLAN, OBJECT_GONE,
    ONE_RESULT, OPEN_TRANSACTION, ObjectKind, ParamStatement, Routine, RoutineKind, ScriptOf, Sink, TABLE_GONE,
    TableDetail, check_one_row, connection_number, is_unreachable_tcp_error, left_out, mentions_transaction_control,
    not_undone, save_edits, settle, statement_label,
};
use crate::config::{Engine, RDS_BUNDLE_PEM, TlsMode};
use crate::csv_file::{Cell, CsvOut};
use crate::plan::{self, Plan};
use crate::result::{ColKind, ColumnMeta, binary_preview, cut_long};
use crate::sqltext::{self, strip_leading_comments};

type TdsClient = Client<Compat<Counted>>;
const NO_STATE: &str = "The server did not say whether a transaction is open. If this session has SHOWPLAN, NOEXEC, \
                        PARSEONLY or FMTONLY on, turn it off first, for example with SET SHOWPLAN_XML OFF.";
const SHOWPLAN: &str = "<ShowPlanXML";

/// What a plan needs to know, and must leave as it was.
struct PlanState {
    /// Whether a transaction is open.
    open: bool,
    text_size: i32,
    /// Whether the user may see plans in this database.
    allowed: bool,
    /// `@@OPTIONS`, such as QUOTED_IDENTIFIER and XACT_ABORT.
    options: i32,
}
const UNEXPECTED: &str = "The server gave an unexpected answer.";
const ATTENTION_TIMEOUT: Duration = Duration::from_secs(5);
/// Cancel waits for the rest of a row that has partly arrived.
const ROW_TIMEOUT: Duration = Duration::from_millis(250);

/// Both waits go on while data keeps coming, up to this limit. On a slow line,
/// what the server had already sent can take many seconds to arrive, and giving
/// up costs the user the session and its open transaction.
const STOP_LIMIT: Duration = Duration::from_secs(30);

/// Counts the bytes received, to tell a slow row from a silent server.
struct Counted {
    stream: TcpStream,
    received: Arc<AtomicU64>,
}

impl AsyncRead for Counted {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.stream).poll_read(cx, buf);
        self.received
            .fetch_add((buf.filled().len() - before) as u64, Ordering::Relaxed);
        polled
    }
}

impl AsyncWrite for Counted {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Waits for `work` as long as the server keeps sending. None means it was
/// silent for `pause`, or that `limit` has passed.
async fn while_receiving<T>(
    work: impl Future<Output = T>,
    received: &AtomicU64,
    pause: Duration,
    limit: Duration,
) -> Option<T> {
    tokio::pin!(work);
    let give_up = tokio::time::Instant::now() + limit;
    let mut seen = received.load(Ordering::Relaxed);

    loop {
        if let Ok(done) = tokio::time::timeout(pause, &mut work).await {
            return Some(done);
        }

        let now = received.load(Ordering::Relaxed);

        if now == seen || tokio::time::Instant::now() >= give_up {
            return None;
        }

        seen = now;
    }
}

/// Reads to the end of a row that has partly arrived, because the driver can
/// stop a query only between rows. `cancel_query` must follow.
async fn finish_row(stream: &mut tiberius::QueryStream<'_>, received: &AtomicU64) {
    let finished = while_receiving(stream.finish_token(), received, ROW_TIMEOUT, STOP_LIMIT).await;

    if finished.is_none() {
        // The server sends the end of this row with the next ones, and it may
        // look for those for a long time.
        stream.cancel_while_waiting();
        while_receiving(stream.finish_token(), received, ATTENTION_TIMEOUT, STOP_LIMIT).await;
    }
}

/// `cargo install` builds with the original driver, which cannot tell whether a
/// row has partly arrived. The patched driver's own methods come first.
#[allow(dead_code)]
trait FinishToken {
    async fn finish_token(&mut self);
    fn cancel_while_waiting(&mut self) {}
}

impl FinishToken for tiberius::QueryStream<'_> {
    async fn finish_token(&mut self) {
        let _ = tokio::time::timeout(ROW_TIMEOUT, self.try_next()).await;
    }
}

struct QueryRun {
    budget: Budget,
    messages: MessageCapture,
}

pub struct Conn {
    client: TdsClient,
    received: Arc<AtomicU64>,
    request: ConnectRequest,
    in_transaction: bool,
    lost_transaction: bool,
    number: u64,
}

impl Conn {
    pub async fn connect(request: &ConnectRequest) -> DbResult<(Conn, String)> {
        let (client, received) = open(request).await?;
        let mut conn = Conn {
            client,
            received,
            request: request.clone(),
            in_transaction: false,
            lost_transaction: false,
            number: connection_number(),
        };
        let product = conn.product().await?;
        Ok((conn, product))
    }

    async fn product(&mut self) -> DbResult<String> {
        let row = self
            .client
            .simple_query("SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(64)), @@VERSION")
            .await
            .map_err(to_error)?
            .into_row()
            .await
            .map_err(to_error)?;

        let Some(row) = row else {
            return Ok("SQL Server".into());
        };

        let version: Option<&str> = row.get(0);
        let banner: Option<&str> = row.get(1);
        let year = banner
            .and_then(|b| {
                b.split_whitespace()
                    .find(|w| w.len() == 4 && w.chars().all(|c| c.is_ascii_digit()))
            })
            .unwrap_or("");
        let mut product = "SQL Server".to_owned();

        if !year.is_empty() {
            product.push(' ');
            product.push_str(year);
        }

        if let Some(version) = version {
            product.push_str(&format!(" ({version})"));
        }

        Ok(product)
    }

    pub async fn close(self) {
        let _ = self.client.close().await;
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

    /// Asks the server: a typed BEGIN TRAN or COMMIT, or an error that
    /// rolled the transaction back, changes it without telling us.
    async fn sync_transaction_state(&mut self) {
        let count = async {
            let row = self.client.simple_query("SELECT @@TRANCOUNT").await?.into_row().await?;
            // With SHOWPLAN on, the answer is a plan and not a number.
            row.map_or(Ok(None), |row| row.try_get::<i32, _>(0))
        };

        if let Ok(Some(count)) = count.await {
            self.in_transaction = count > 0;
        }
    }

    pub async fn ping(&mut self) -> DbResult<()> {
        self.client
            .simple_query("SELECT 1")
            .await
            .map_err(to_error)?
            .into_row()
            .await
            .map_err(to_error)?;
        Ok(())
    }

    pub async fn begin(&mut self) -> DbResult<()> {
        self.client.begin_transaction().await.map_err(to_error)?;
        self.in_transaction = true;
        Ok(())
    }

    pub async fn commit(&mut self) -> DbResult<()> {
        let result = self.client.commit_transaction().await.map_err(to_error);
        self.transaction_ended(result).await
    }

    pub async fn rollback(&mut self) -> DbResult<()> {
        let result = self.client.rollback_transaction().await.map_err(to_error);
        self.transaction_ended(result).await
    }

    /// A refused COMMIT can leave the transaction open.
    async fn transaction_ended(&mut self, result: DbResult<()>) -> DbResult<()> {
        match &result {
            Ok(()) => self.in_transaction = false,
            Err(error) if error.lost => {}
            Err(_) => self.sync_transaction_state().await,
        }

        result
    }

    /// After an interrupted read the stream can be out of step; start over.
    async fn reconnect(&mut self) -> DbResult<()> {
        (self.client, self.received) = tokio::time::timeout(self.request.timeout, open(&self.request))
            .await
            .map_err(|_| DbError::lost("Timed out while reconnecting."))??;
        self.number = connection_number();
        // The server rolls back what the old connection had open.
        self.lost_transaction |= self.in_transaction;
        self.in_transaction = false;
        Ok(())
    }

    pub async fn execute(
        &mut self,
        sql: &str,
        options: &ExecOptions,
        mut sink: Sink<'_>,
        cancel: &CancellationToken,
    ) -> DbResult<()> {
        let may_have_transaction = self.in_transaction || mentions_transaction_control(Engine::SqlServer, sql);
        let outcome = self
            .run_batches(sql, options, &mut sink, cancel, may_have_transaction)
            .await;
        let lost = outcome.as_ref().is_err_and(|e| e.lost);

        if !options.read_only && !lost && may_have_transaction {
            self.sync_transaction_state().await;
        }

        outcome
    }

    async fn run_batches(
        &mut self,
        sql: &str,
        options: &ExecOptions,
        sink: &mut Sink<'_>,
        cancel: &CancellationToken,
        may_have_transaction: bool,
    ) -> DbResult<()> {
        let mut run = QueryRun {
            budget: Budget::new(options),
            messages: MessageCapture::new(),
        };

        for batch_range in sqltext::split_go_batches(sql) {
            let batch = &sql[batch_range.clone()];
            let batch_line = sqltext::line_of(sql, batch_range.start);

            for chunk in split_batch(batch) {
                if cancel.is_cancelled() {
                    return Err(DbError::cancelled());
                }

                if run.budget.spent() {
                    sink(ExecEvent::Message(BUDGET_SPENT.into()));
                    return Ok(());
                }

                let text = &batch[chunk.range.clone()];
                let first_line = batch_line + sqltext::line_of(batch, chunk.range.start) - 1;

                let outcome = if chunk.kind == ChunkKind::Counted {
                    self.execute_counted(text, sink, cancel, may_have_transaction, &run.messages)
                        .await
                } else {
                    let server_cap = if chunk.can_limit_rows && may_have_transaction {
                        i32::try_from(run.budget.row_cap.saturating_add(1)).ok()
                    } else {
                        None
                    };
                    self.stream_query(text, &mut run, sink, cancel, may_have_transaction, server_cap)
                        .await
                };

                run.messages.forward(sink);
                outcome.map_err(|e| e.with_line_offset(first_line))?;

                if chunk.kind == ChunkKind::Ddl {
                    sink(ExecEvent::Affected {
                        statement: statement_label(Engine::SqlServer, text),
                        rows: 0,
                    });
                }
            }
        }

        Ok(())
    }

    async fn execute_counted(
        &mut self,
        text: &str,
        sink: &mut Sink<'_>,
        cancel: &CancellationToken,
        may_have_transaction: bool,
        messages: &MessageCapture,
    ) -> DbResult<()> {
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            result = messages.observe(self.client.execute(text, &[])) => Some(result),
        };

        let Some(result) = result else {
            self.stop_running(may_have_transaction).await?;
            return Err(DbError::cancelled());
        };

        let result = result.map_err(to_error)?;
        let counts = result.rows_affected();
        let label = statement_label(Engine::SqlServer, text);

        if counts.is_empty() {
            sink(ExecEvent::Affected {
                statement: label,
                rows: 0,
            });
            return Ok(());
        }

        for count in counts {
            sink(ExecEvent::Affected {
                statement: label.clone(),
                rows: *count,
            });
        }

        Ok(())
    }

    async fn stream_query(
        &mut self,
        text: &str,
        run: &mut QueryRun,
        sink: &mut Sink<'_>,
        cancel: &CancellationToken,
        may_have_transaction: bool,
        server_cap: Option<i32>,
    ) -> DbResult<()> {
        let mut stopped_early = false;
        let mut interrupted = false;
        let mut failure = None;

        {
            let stream = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                stream = run.messages.observe(async {
                    match server_cap {
                        // This SELECT temporarily replaces the session's ROWCOUNT.
                        // sp_executesql restores the previous setting on return.
                        Some(limit) => self.client.query(format!("SET ROWCOUNT {limit}; {text}"), &[]).await,
                        None => self.client.simple_query(text).await,
                    }
                }) => Some(stream),
            };

            let Some(stream) = stream else {
                drop(stream);
                self.stop_running(may_have_transaction).await?;
                return Err(DbError::cancelled());
            };

            let mut stream = stream.map_err(to_error)?;
            let mut collector: Option<Collector> = None;
            let mut capped = None;

            loop {
                let due = collector.as_ref().and_then(Collector::flush_due);
                let item = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        finish_row(&mut stream, &self.received).await;

                        interrupted = true;
                        break;
                    }
                    item = run.messages.observe(stream.try_next()) => item,
                    _ = super::sleep_until(due) => {
                        if let Some(active) = collector.as_mut() {
                            active.flush(sink);
                        }

                        continue;
                    }
                };

                match item {
                    Ok(None) => break,
                    Ok(Some(QueryItem::Metadata(meta))) => {
                        if let Some(done) = collector.take() {
                            run.budget.finish(done, sink, None);
                        }

                        let columns = meta.columns().iter().map(column_meta).collect();
                        collector = Some(run.budget.start(sink, columns));
                    }
                    Ok(Some(QueryItem::Row(row))) => {
                        let Some(active) = collector.as_mut() else {
                            continue;
                        };

                        if let Some(reason) = active.push(sink, row.cells().map(|(_, data)| cell_text(data))) {
                            let drain = server_cap.is_some() && matches!(reason, crate::result::Capped::RowCap(_));
                            capped = Some(reason);
                            if drain {
                                // The extra row proves truncation. Read through the response boundary.
                                continue;
                            }
                            stopped_early = true;
                            break;
                        }
                    }
                    Err(error) => {
                        failure = Some(to_error(error));
                        break;
                    }
                }
            }

            if let Some(done) = collector.take() {
                run.budget.finish(done, sink, capped);
            }
        }

        if interrupted {
            self.stop_running(may_have_transaction).await?;
            return Err(DbError::cancelled());
        }

        if stopped_early {
            self.stop_running(may_have_transaction).await?;
        }

        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Whether a transaction is open, and whether the driver reads `money`
    /// exactly. The original one reads it as a float.
    async fn session_state(&mut self) -> DbResult<(bool, bool)> {
        let row = self
            .client
            .simple_query("SELECT @@TRANCOUNT, CAST(0 AS money)")
            .await
            .map_err(to_error)?
            .into_row()
            .await
            .map_err(to_error)?;
        let state = |row: tiberius::Row| {
            let count: i32 = read(&row, 0).ok()??;
            let (_, money) = row.cells().nth(1)?;
            Some((count > 0, matches!(money, ColumnData::Numeric(_))))
        };
        row.and_then(state).ok_or_else(|| DbError::new(NO_STATE))
    }

    async fn first_row(&mut self, sql: &str) -> DbResult<Option<tiberius::Row>> {
        let answer = self.client.simple_query(sql).await.map_err(to_error)?;
        answer.into_row().await.map_err(to_error)
    }

    /// While SHOWPLAN_XML is on, the server compiles every batch and runs none.
    /// It stays on until it is turned off, so both ends are checked: without
    /// the first, the statement would run, and without the second, later runs
    /// would silently do nothing.
    pub async fn explain(&mut self, sql: &str, cancel: &CancellationToken) -> DbResult<Plan> {
        // `GO` is not SQL: the server must not see it.
        let batches = sqltext::split_go_batches(sql);
        let [batch] = batches.as_slice() else {
            return Err(DbError::new("Only one batch at a time can have a plan."));
        };
        let first_line = sqltext::line_of(sql, batch.start);
        let number = self.number;

        let before = settle(self.plan_state(), cancel).await?;
        self.in_transaction = before.open;

        // Without the permission, or with XACT_ABORT on, a plan that fails
        // rolls the transaction back.
        if before.open {
            return Err(DbError::new(OPEN_TRANSACTION));
        }

        if !before.allowed {
            return Err(DbError::new(
                "You have no permission to see plans in this database. It is called SHOWPLAN.",
            ));
        }

        let outcome = match settle(self.showplan_on(), cancel).await {
            Ok(()) => self.ask_plan(&sql[batch.clone()], cancel).await,
            Err(error) => Err(error),
        };

        // `reconnect` made a new connection, which has nothing to undo.
        if self.number != number || outcome.as_ref().is_err_and(|e| e.lost) {
            return outcome;
        }

        settle(self.showplan_off(&before), cancel).await.map_err(|error| {
            let reason = "The connection was closed, because it could not be switched back from plans";
            not_undone(reason, &error, &outcome)
        })?;
        outcome.map_err(|error| error.with_line_offset(first_line))
    }

    async fn plan_state(&mut self) -> DbResult<PlanState> {
        let row = self
            .first_row(
                "SELECT @@TRANCOUNT, @@TEXTSIZE, HAS_PERMS_BY_NAME(QUOTENAME(DB_NAME()), 'DATABASE', 'SHOWPLAN'), \
                 @@OPTIONS",
            )
            .await?;
        let state = |row: tiberius::Row| {
            let count: i32 = read(&row, 0).ok()??;
            let text_size: i32 = read(&row, 1).ok()??;
            let allowed: Option<i32> = read(&row, 2).ok()?;
            Some(PlanState {
                open: count > 0,
                text_size,
                allowed: allowed == Some(1),
                options: read(&row, 3).ok()??,
            })
        };
        row.and_then(state).ok_or_else(|| DbError::new(NO_STATE))
    }

    async fn showplan_on(&mut self) -> DbResult<()> {
        // A smaller size would cut the plan off.
        self.simple("SET TEXTSIZE -1").await?;
        self.simple("SET SHOWPLAN_XML ON").await?;
        let row = self.first_row("SELECT 1").await?;
        let is_on = row.is_some_and(|row| matches!(read::<&str>(&row, 0), Ok(Some(xml)) if xml.starts_with(SHOWPLAN)));

        if is_on {
            Ok(())
        } else {
            Err(DbError::new(
                "The server did not switch to plans, so the statement was not sent.",
            ))
        }
    }

    async fn showplan_off(&mut self, before: &PlanState) -> DbResult<()> {
        let text_size = before.text_size;
        self.simple("SET SHOWPLAN_XML OFF").await?;
        self.simple(&format!("SET TEXTSIZE {text_size}")).await?;
        let now = self.plan_state().await?;
        self.in_transaction = now.open;

        if (now.text_size, now.options) == (text_size, before.options) {
            Ok(())
        } else {
            Err(DbError::new("The settings of the session are not what they were."))
        }
    }

    async fn ask_plan(&mut self, batch: &str, cancel: &CancellationToken) -> DbResult<Plan> {
        if cancel.is_cancelled() {
            return Err(DbError::cancelled());
        }

        let answer = async {
            let answer = self.client.simple_query(batch).await?;
            answer.into_results().await
        };
        let answer = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            answer = answer => Some(answer),
        };
        let Some(answer) = answer else {
            // No transaction is open, so a new connection loses none.
            self.stop_running(false).await?;
            return Err(DbError::cancelled());
        };

        let answer = answer.map_err(to_error)?;
        let mut rows = answer.iter().flatten();
        let (Some(row), None) = (rows.next(), rows.next()) else {
            return Err(DbError::new(NO_PLAN));
        };

        match read::<&str>(row, 0)? {
            Some(xml) if xml.starts_with(SHOWPLAN) => Ok(plan::sql_server(xml)),
            _ => Err(DbError::new(NO_PLAN)),
        }
    }

    pub async fn export(&mut self, sql: &str, out: &mut CsvOut, cancel: &CancellationToken) -> DbResult<()> {
        // `GO` is not SQL: the server must not see it.
        let batches = sqltext::split_go_batches(sql);
        let [batch] = batches.as_slice() else {
            return Err(DbError::new(ONE_RESULT));
        };
        let first_line = sqltext::line_of(sql, batch.start);
        let sql = &sql[batch.clone()];

        let (open, exact_money) = settle(self.session_state(), cancel).await?;
        self.in_transaction = open;
        let number = self.number;

        // sp_executesql, which `query` uses, puts the settings back when it
        // returns. All on the first line, so that line numbers stay right.
        let implicit = if self.in_transaction {
            ""
        } else {
            "SET IMPLICIT_TRANSACTIONS OFF; "
        };
        let text = format!("SET ROWCOUNT 0; SET TEXTSIZE -1; {implicit}{sql}");
        let outcome = self
            .export_rows(&text, exact_money, out, cancel)
            .await
            .map_err(|error| error.with_line_offset(first_line));

        // A new connection has no transaction: `reconnect` took note of that.
        if self.number != number || outcome.as_ref().is_err_and(|e| e.lost) {
            return outcome;
        }

        // With XACT_ABORT on, a query that was stopped or failed ended it.
        let (left, _) = settle(self.session_state(), cancel)
            .await
            .map_err(|error| DbError { lost: true, ..error })?;
        self.lost_transaction |= open && !left;
        self.in_transaction = left;
        outcome
    }

    async fn export_rows(
        &mut self,
        text: &str,
        exact_money: bool,
        out: &mut CsvOut,
        cancel: &CancellationToken,
    ) -> DbResult<()> {
        let in_transaction = self.in_transaction;
        let mut stopped = false;
        let mut failure = None;

        if cancel.is_cancelled() {
            return Err(DbError::cancelled());
        }

        'read: {
            let stream = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                stream = self.client.query(text, &[]) => Some(stream),
            };
            let Some(stream) = stream else {
                stopped = true;
                break 'read;
            };
            let mut stream = stream.map_err(to_error)?;

            loop {
                let item = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    item = stream.try_next() => Some(item),
                    _ = out.writer_failed() => if out.read_on(in_transaction) { continue } else { None },
                };
                let Some(item) = item else {
                    finish_row(&mut stream, &self.received).await;
                    stopped = true;
                    break;
                };

                let written = match item {
                    Ok(None) => break,
                    Ok(Some(_)) if out.failure().is_some() => Ok(()),
                    Ok(Some(QueryItem::Metadata(_))) if out.started() => Err(out.fail(ONE_RESULT)),
                    Ok(Some(QueryItem::Metadata(meta))) => {
                        out.start(meta.columns().iter().map(|c| c.name()));
                        Ok(())
                    }
                    Ok(Some(QueryItem::Row(row))) => {
                        let cells: Vec<_> = row.cells().collect();
                        out.row(cancel, |i| file_text(cells[i].0.column_type(), cells[i].1, exact_money))
                            .await
                    }
                    Err(error) => {
                        failure = Some(to_error(error));
                        break;
                    }
                };

                if written.is_err() && !out.read_on(in_transaction) {
                    stopped = true;
                    break;
                }
            }
        }

        if stopped {
            self.stop_running(in_transaction).await?;
            return Err(DbError::cancelled());
        }

        match failure {
            Some(error) => Err(error),
            None if out.failure().is_some() => Err(DbError::cancelled()),
            None if !out.started() => Err(DbError::new(NO_COLUMNS)),
            None => Ok(()),
        }
    }

    async fn stop_running(&mut self, may_have_transaction: bool) -> DbResult<()> {
        let stop = self.client.cancel_query();
        let cause = match while_receiving(stop, &self.received, ATTENTION_TIMEOUT, STOP_LIMIT).await {
            Some(Ok(())) => return Ok(()),
            Some(Err(error)) => error.to_string(),
            None => "timed out waiting for the server".to_owned(),
        };

        // Without the acknowledgment, further requests could get stale results.
        if may_have_transaction {
            return Err(DbError::lost(format!(
                "Could not confirm the query stopped: {cause}. The connection cannot be reused and any open transaction will be rolled back."
            )));
        }

        self.reconnect().await.map_err(|error| {
            DbError::lost(format!(
                "Could not confirm the query stopped: {cause}. Reconnect failed: {error}"
            ))
        })
    }

    pub async fn list_databases(&mut self) -> DbResult<Vec<String>> {
        self.strings(
            "SELECT name FROM sys.databases WHERE state = 0 AND HAS_DBACCESS(name) = 1 ORDER BY name",
            &[],
        )
        .await
    }

    pub async fn list_schemas(&mut self) -> DbResult<Vec<String>> {
        self.strings(
            "SELECT s.name FROM sys.schemas s \
             WHERE s.name = 'dbo' OR EXISTS (SELECT 1 FROM sys.objects o WHERE o.schema_id = s.schema_id AND (o.type IN ('U', 'V') \
               OR (o.type IN ('P', 'PC', 'FN', 'IF', 'TF', 'FS', 'FT') AND o.is_ms_shipped = 0))) \
             ORDER BY CASE WHEN s.name = 'dbo' THEN 0 ELSE 1 END, s.name",
            &[],
        )
        .await
    }

    pub async fn list_objects(&mut self, schema: &str) -> DbResult<Vec<DbObject>> {
        let schema = schema.to_owned();
        let rows = self
            .client
            .query(
                "SELECT o.name, RTRIM(o.type), \
                   (SELECT SUM(p.rows) FROM sys.partitions p WHERE p.object_id = o.object_id AND p.index_id IN (0, 1)) \
                 FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE s.name = @P1 AND o.type IN ('U', 'V') ORDER BY o.name",
                &[&schema],
            )
            .await
            .map_err(to_error)?
            .into_first_result()
            .await
            .map_err(to_error)?;

        Ok(rows
            .iter()
            .map(|row| {
                let name: &str = row.get(0).unwrap_or_default();
                let kind: &str = row.get(1).unwrap_or_default();
                let rows: Option<i64> = row.get(2);
                DbObject {
                    name: name.to_owned(),
                    kind: if kind == "V" {
                        ObjectKind::View
                    } else {
                        ObjectKind::Table
                    },
                    row_estimate: if kind == "V" { None } else { rows },
                }
            })
            .collect())
    }

    pub async fn list_columns(&mut self, schema: &str) -> DbResult<Vec<ColumnInfo>> {
        let schema = schema.to_owned();
        let rows = self
            .client
            .query(
                "SELECT o.name, c.name, TYPE_NAME(c.user_type_id), c.max_length, c.precision, c.scale, c.is_nullable, \
                   CAST(CASE WHEN ic.column_id IS NULL THEN 0 ELSE 1 END AS bit) \
                 FROM sys.columns c \
                 JOIN sys.objects o ON o.object_id = c.object_id \
                 JOIN sys.schemas s ON s.schema_id = o.schema_id \
                 LEFT JOIN sys.indexes i ON i.object_id = o.object_id AND i.is_primary_key = 1 \
                 LEFT JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.column_id = c.column_id \
                 WHERE s.name = @P1 AND o.type IN ('U', 'V') \
                 ORDER BY o.name, c.column_id",
                &[&schema],
            )
            .await
            .map_err(to_error)?
            .into_first_result()
            .await
            .map_err(to_error)?;

        Ok(rows
            .iter()
            .map(|row| {
                let table: &str = row.get(0).unwrap_or_default();
                let name: &str = row.get(1).unwrap_or_default();
                let type_name: &str = row.get(2).unwrap_or_default();
                let max_length: i16 = row.get(3).unwrap_or_default();
                let precision: u8 = row.get(4).unwrap_or_default();
                let scale: u8 = row.get(5).unwrap_or_default();
                let nullable: bool = row.get(6).unwrap_or(true);
                let primary_key: bool = row.get(7).unwrap_or(false);
                ColumnInfo {
                    table: table.to_owned(),
                    name: name.to_owned(),
                    type_name: full_type_name(type_name, max_length, precision, scale),
                    nullable,
                    primary_key,
                }
            })
            .collect())
    }

    pub async fn table_detail(&mut self, schema: &str, table: &str) -> DbResult<TableDetail> {
        // The lock timeout of the session bounds the wait for an open ALTER.
        const SQL: &str = "\
            DECLARE @id int = (SELECT o.object_id FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
              WHERE s.name = @P1 AND o.name = @P2 AND o.type IN ('U', 'V')); \
            SELECT @id; \
            SELECT i.name, i.type, i.type_desc, i.is_unique, i.is_primary_key, i.is_disabled, i.filter_definition, \
                c.name, ic.key_ordinal, ic.is_descending_key, ic.is_included_column \
              FROM sys.indexes i \
              LEFT JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
              LEFT JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
              WHERE i.object_id = @id AND i.type > 0 AND i.is_hypothetical = 0 \
              ORDER BY i.index_id, ic.key_ordinal, ic.index_column_id; \
            SELECT f.name, s.name, t.name, c.name, r.name, f.delete_referential_action, f.update_referential_action \
              FROM sys.foreign_keys f \
              JOIN sys.foreign_key_columns k ON k.constraint_object_id = f.object_id \
              JOIN sys.objects t ON t.object_id = f.referenced_object_id \
              JOIN sys.schemas s ON s.schema_id = t.schema_id \
              JOIN sys.columns c ON c.object_id = k.parent_object_id AND c.column_id = k.parent_column_id \
              JOIN sys.columns r ON r.object_id = k.referenced_object_id AND r.column_id = k.referenced_column_id \
              WHERE f.parent_object_id = @id \
              ORDER BY f.object_id, k.constraint_column_id";

        let results = self.results(SQL, &[&schema, &table]).await?;
        let [found, indexes, foreign_keys] = results.as_slice() else {
            return Err(DbError::new(UNEXPECTED));
        };

        if found.first().map_or(Ok(None), |row| read::<i32>(row, 0))?.is_none() {
            return Err(DbError::new(TABLE_GONE));
        }

        let mut detail = TableDetail::default();

        for row in indexes {
            let name = text(row, 0)?;

            if detail.indexes.last().is_none_or(|index| index.name != name) {
                detail.indexes.push(IndexInfo {
                    name,
                    unique: read(row, 3)?.unwrap_or(false),
                    primary_key: read(row, 4)?.unwrap_or(false),
                    method: match read::<u8>(row, 1)? {
                        Some(1 | 2) => None,
                        Some(5 | 6) => Some("columnstore".into()),
                        Some(7) => Some("hash".into()),
                        _ => Some(text(row, 2)?.to_lowercase()),
                    },
                    filter: read::<&str>(row, 6)?.map(str::to_owned),
                    unused: read(row, 5)?.unwrap_or(false).then_some("disabled"),
                    ..Default::default()
                });
            }

            let (Some(index), Some(column)) = (detail.indexes.last_mut(), read::<&str>(row, 7)?) else {
                continue;
            };

            // The catalog calls the columns of a columnstore index "included".
            if read::<u8>(row, 8)?.is_some_and(|place| place > 0) || index.method.as_deref() == Some("columnstore") {
                let descending = read(row, 9)?.unwrap_or(false);
                index
                    .columns
                    .push(format!("{column}{}", if descending { " DESC" } else { "" }));
            } else if read(row, 10)?.unwrap_or(false) {
                index.included.push(column.to_owned());
            }
            // Any other column is there only for the partitions of the table.
        }

        for row in foreign_keys {
            let name = text(row, 0)?;

            if detail.foreign_keys.last().is_none_or(|key| key.name != name) {
                let rule = |column| {
                    Ok(match read::<u8>(row, column)? {
                        Some(1) => Some("cascade".to_owned()),
                        Some(2) => Some("set null".to_owned()),
                        Some(3) => Some("set default".to_owned()),
                        _ => None,
                    })
                };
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
        const SQL: &str = "\
            SELECT o.object_id, o.name, RTRIM(o.type) \
              FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
              WHERE s.name = @P1 AND o.type IN ('P', 'PC', 'FN', 'IF', 'TF', 'FS', 'FT') AND o.is_ms_shipped = 0; \
            SELECT p.object_id, p.name, TYPE_NAME(p.user_type_id), p.max_length, p.precision, p.scale, p.is_output \
              FROM sys.parameters p JOIN sys.objects o ON o.object_id = p.object_id JOIN sys.schemas s ON s.schema_id = o.schema_id \
              WHERE s.name = @P1 AND o.type IN ('P', 'PC', 'FN', 'IF', 'TF', 'FS', 'FT') AND o.is_ms_shipped = 0 AND p.parameter_id > 0 \
              ORDER BY p.object_id, p.parameter_id";
        let results = self.results(SQL, &[&schema]).await?;
        let [objects, parameters] = results.as_slice() else {
            return Err(DbError::new(UNEXPECTED));
        };
        let mut arguments: HashMap<i32, Vec<String>> = HashMap::new();

        for row in parameters {
            let kind = full_type_name(
                &text(row, 2)?,
                read(row, 3)?.unwrap_or_default(),
                read(row, 4)?.unwrap_or_default(),
                read(row, 5)?.unwrap_or_default(),
            );
            let output = if read(row, 6)?.unwrap_or(false) { " output" } else { "" };
            arguments
                .entry(read(row, 0)?.unwrap_or_default())
                .or_default()
                .push(format!("{} {kind}{output}", text(row, 1)?));
        }

        objects
            .iter()
            .map(|row| {
                let id: i32 = read(row, 0)?.unwrap_or_default();
                Ok(Routine {
                    name: text(row, 1)?,
                    arguments: arguments.remove(&id).unwrap_or_default().join(", "),
                    kind: if text(row, 2)?.starts_with('P') {
                        RoutineKind::Procedure
                    } else {
                        RoutineKind::Function
                    },
                    id: None,
                })
            })
            .collect()
    }

    pub async fn create_script(&mut self, schema: &str, object: &ScriptOf) -> DbResult<String> {
        const SQL: &str = "\
            SELECT RTRIM(o.type), o.name, s.name, m.definition, m.uses_ansi_nulls, m.uses_quoted_identifier \
              FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
              LEFT JOIN sys.sql_modules m ON m.object_id = o.object_id \
              WHERE s.name = @P1 AND o.name = @P2 AND o.type IN ('V', 'P', 'PC', 'FN', 'IF', 'TF', 'FS', 'FT'); \
            WITH o AS (SELECT o.object_id FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
              WHERE s.name = @P1 AND o.name = @P2) \
            SELECT x.thing FROM ( \
              SELECT 1 AS place, CAST('trigger ' + t.name AS nvarchar(200)) AS thing FROM o JOIN sys.triggers t ON t.parent_id = o.object_id \
              UNION ALL SELECT 2, 'index ' + i.name FROM o JOIN sys.indexes i ON i.object_id = o.object_id \
                WHERE i.name IS NOT NULL AND OBJECTPROPERTY(o.object_id, 'IsView') = 1 \
              UNION ALL SELECT DISTINCT 3, 'permissions' FROM o JOIN sys.database_permissions p ON p.class = 1 AND p.major_id = o.object_id \
              UNION ALL SELECT DISTINCT 4, 'extended properties' FROM o JOIN sys.extended_properties e ON e.class = 1 AND e.major_id = o.object_id \
            ) x ORDER BY x.place, x.thing";

        if let ScriptOf::Table(name) = object {
            return self.table_script(schema, name).await;
        }

        let results = self.results(SQL, &[&schema, &object.name()]).await?;
        let Some(row) = results.first().and_then(|rows| rows.first()) else {
            return Err(DbError::new(OBJECT_GONE));
        };

        if matches!(text(row, 0)?.as_str(), "PC" | "FS" | "FT") {
            return Err(DbError::new("This routine is a .NET assembly and has no SQL text."));
        }

        let Some(definition) = read::<&str>(row, 3)? else {
            return Err(DbError::new(
                "The definition is encrypted, or your user may not read it.",
            ));
        };
        let missing: DbResult<Vec<String>> = results.iter().skip(1).flatten().map(|row| text(row, 0)).collect();
        let missing = left_out(&missing?);
        let mut notes = String::new();

        if !creates(definition, &text(row, 2)?, &text(row, 1)?) {
            notes.push_str("-- Renamed or moved: this text still has the old name.\n");
        }

        for (column, setting) in [(4, "ANSI_NULLS"), (5, "QUOTED_IDENTIFIER")] {
            if !read(row, column)?.unwrap_or(true) {
                notes.push_str(&format!(
                    "-- Made with SET {setting} OFF. Set it again before you run this.\n"
                ));
            }
        }

        Ok(notes + &missing + definition)
    }

    async fn table_script(&mut self, schema: &str, table: &str) -> DbResult<String> {
        // Whole rows, so that a setting of a newer server is noticed.
        const SQL: &str = "\
            DECLARE @id int = (SELECT t.object_id FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id \
              WHERE s.name = @P1 AND t.name = @P2); \
            SELECT @id, HAS_PERMS_BY_NAME(QUOTENAME(@P1) + N'.' + QUOTENAME(@P2), N'OBJECT', N'VIEW DEFINITION'), \
              HAS_PERMS_BY_NAME(QUOTENAME(DB_NAME()), N'DATABASE', N'VIEW DEFINITION'), \
              CASE WHEN OBJECT_ID('sys.sensitivity_classifications') IS NULL THEN 1 \
                ELSE HAS_PERMS_BY_NAME(QUOTENAME(DB_NAME()), N'DATABASE', N'VIEW ANY SENSITIVITY CLASSIFICATION') END; \
            SELECT t.*, CASE WHEN d.is_default = 0 THEN d.name END AS x_lob_space \
              FROM sys.tables t LEFT JOIN sys.data_spaces d ON d.data_space_id = t.lob_data_space_id WHERE t.object_id = @id; \
            SELECT c.*, ty.name AS x_type, SCHEMA_NAME(ty.schema_id) AS x_type_schema, ty.is_user_defined AS x_user_type, \
                TYPE_NAME(c.system_type_id) AS x_base_type, \
                CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS nvarchar(128)) AS x_database_collation, \
                cc.definition AS x_computed, cc.is_persisted AS x_persisted, \
                CAST(ic.seed_value AS nvarchar(60)) AS x_seed, CAST(ic.increment_value AS nvarchar(60)) AS x_increment, \
                ic.is_not_for_replication AS x_not_for_replication \
              FROM sys.columns c LEFT JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
              LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id \
              LEFT JOIN sys.identity_columns ic ON ic.object_id = c.object_id AND ic.column_id = c.column_id \
              WHERE c.object_id = @id ORDER BY c.column_id; \
            SELECT * FROM sys.default_constraints WHERE parent_object_id = @id; \
            SELECT * FROM sys.check_constraints WHERE parent_object_id = @id ORDER BY name; \
            SELECT i.*, d.type AS x_space_type, CASE WHEN d.is_default = 0 AND d.type <> 'PS' THEN d.name END AS x_space, \
                k.type AS x_key, k.is_system_named AS x_key_system_named, st.no_recompute AS x_no_recompute \
              FROM sys.indexes i LEFT JOIN sys.data_spaces d ON d.data_space_id = i.data_space_id \
              LEFT JOIN sys.key_constraints k ON k.parent_object_id = i.object_id AND k.unique_index_id = i.index_id \
              LEFT JOIN sys.stats st ON st.object_id = i.object_id AND st.stats_id = i.index_id \
              WHERE i.object_id = @id AND i.is_hypothetical = 0 ORDER BY i.index_id; \
            SELECT ic.*, c.name AS x_name FROM sys.index_columns ic \
              LEFT JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
              WHERE ic.object_id = @id ORDER BY ic.index_id, ic.key_ordinal, ic.index_column_id; \
            SELECT * FROM sys.partitions WHERE object_id = @id AND partition_number = 1; \
            SELECT * FROM sys.stats WHERE object_id = @id AND user_created = 0 AND auto_created = 0; \
            SELECT f.*, SCHEMA_NAME(r.schema_id) AS x_ref_schema, r.name AS x_ref_table \
              FROM sys.foreign_keys f LEFT JOIN sys.objects r ON r.object_id = f.referenced_object_id \
              WHERE f.parent_object_id = @id ORDER BY f.name; \
            SELECT fc.*, c.name AS x_column, rc.name AS x_ref_column FROM sys.foreign_key_columns fc \
              LEFT JOIN sys.columns c ON c.object_id = fc.parent_object_id AND c.column_id = fc.parent_column_id \
              LEFT JOIN sys.columns rc ON rc.object_id = fc.referenced_object_id AND rc.column_id = fc.referenced_column_id \
              WHERE fc.parent_object_id = @id ORDER BY fc.constraint_object_id, fc.constraint_column_id; \
            SELECT x.thing FROM ( \
              SELECT 1 AS place, CAST('trigger ' + name AS nvarchar(200)) AS thing FROM sys.triggers WHERE parent_id = @id \
              UNION ALL SELECT 2, 'statistics ' + name FROM sys.stats WHERE object_id = @id AND user_created = 1 \
              UNION ALL SELECT 3, 'the full-text index' FROM sys.fulltext_indexes WHERE object_id = @id \
              UNION ALL SELECT 4, 'change tracking' FROM sys.change_tracking_tables WHERE object_id = @id \
              UNION ALL SELECT DISTINCT 5, 'permissions' FROM sys.database_permissions WHERE class = 1 AND major_id = @id \
              UNION ALL SELECT DISTINCT 6, 'extended properties' FROM sys.extended_properties \
                WHERE class IN (1, 7) AND (major_id = @id OR major_id IN (SELECT object_id FROM sys.objects WHERE parent_object_id = @id)) \
            ) x ORDER BY x.place, x.thing; \
            IF OBJECT_ID('sys.security_predicates') IS NOT NULL \
              SELECT DISTINCT CAST('security policy ' + OBJECT_NAME(object_id) AS nvarchar(200)) \
                FROM sys.security_predicates WHERE target_object_id = @id; \
            IF OBJECT_ID('sys.sensitivity_classifications') IS NOT NULL \
              SELECT DISTINCT CAST('sensitivity classifications' AS nvarchar(200)) \
                FROM sys.sensitivity_classifications WHERE class = 1 AND major_id = @id";
        // The server would go on after a lock timeout, and each statement would
        // wait again.
        let batch = format!("BEGIN TRY {SQL}; END TRY BEGIN CATCH THROW; END CATCH");
        let mut results = self.results(&batch, &[&schema, &table]).await?.into_iter();
        let mut next = || results.next().unwrap_or_default();
        let found = next();
        let Some(found) = found.first() else {
            return Err(DbError::new(UNEXPECTED));
        };

        if read::<i32>(found, 0)?.is_none() {
            return Err(DbError::new(OBJECT_GONE));
        }

        // Without it the server leaves out rows and texts.
        if read::<i32>(found, 1)? != Some(1) {
            return Err(DbError::new(MAY_NOT_READ));
        }

        let mut rows = || next().iter().map(catalog_row).collect::<Vec<_>>();
        let whole = rows().pop().ok_or_else(|| DbError::new(OBJECT_GONE))?;
        let mut source = SqlServerTable {
            schema: schema.to_owned(),
            name: table.to_owned(),
            table: whole,
            columns: rows(),
            defaults: rows(),
            checks: rows(),
            indexes: rows(),
            index_columns: rows(),
            partitions: rows(),
            statistics: rows(),
            foreign_keys: rows(),
            foreign_key_columns: rows(),
            missing: Vec::new(),
        };

        for row in results.flatten() {
            source.missing.push(text(&row, 0)?);
        }

        if read::<i32>(found, 2)? != Some(1) {
            source
                .missing
                .push("security policies and permissions that your user may not see".into());
        }

        if read::<i32>(found, 3)? != Some(1) {
            source
                .missing
                .push("sensitivity classifications that your user may not see".into());
        }

        script::sql_server(source)
    }

    /// Runs a batch and reads all its results.
    async fn results(&mut self, sql: &str, params: &[&dyn ToSql]) -> DbResult<Vec<Vec<tiberius::Row>>> {
        self.client
            .query(sql, params)
            .await
            .map_err(to_error)?
            .into_results()
            .await
            .map_err(to_error)
    }

    pub async fn apply(&mut self, statements: &[ParamStatement], cancel: &CancellationToken) -> DbResult<Vec<u64>> {
        // Inside the user's transaction, a savepoint undoes just this set.
        let own_transaction = !self.in_transaction;
        let number = self.number;

        if own_transaction {
            let begin = async { self.client.begin_transaction().await.map_err(to_error) };
            settle(begin, cancel).await?;
        } else {
            settle(self.simple("SAVE TRANSACTION jbdb_apply"), cancel).await?;
        }

        let mut outcome = self.apply_all(statements, cancel).await;

        if outcome.is_ok() && own_transaction {
            let commit = async { self.client.commit_transaction().await.map_err(to_error) };

            if let Err(error) = save_edits(commit, cancel).await {
                outcome = Err(error);
            }
        }

        // A new connection has nothing to undo.
        if outcome.is_ok() || self.number != number || outcome.as_ref().is_err_and(|e| e.lost) {
            return outcome;
        }

        // With XACT_ABORT on, or after a ROLLBACK in a trigger, there is no
        // transaction left, so only the server knows whether this worked.
        let undo = async {
            if own_transaction {
                let _ = self.client.rollback_transaction().await;
            } else {
                let _ = self.simple("ROLLBACK TRANSACTION jbdb_apply").await;
            }

            self.session_state().await
        };

        match settle(undo, cancel).await {
            Ok((open, _)) if own_transaction && open => {
                let error = DbError::new("a transaction is still open");
                Err(not_undone(EDITS_NOT_UNDONE, &error, &outcome))
            }
            Ok((open, _)) => {
                self.in_transaction = open;
                outcome
            }
            Err(error) => Err(not_undone(EDITS_NOT_UNDONE, &error, &outcome)),
        }
    }

    async fn apply_all(&mut self, statements: &[ParamStatement], cancel: &CancellationToken) -> DbResult<Vec<u64>> {
        let mut counts = Vec::with_capacity(statements.len());

        for (index, statement) in statements.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(DbError::cancelled());
            }

            let answer = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                answer = self.apply_one(statement) => Some(answer),
            };

            let Some(answer) = answer else {
                self.stop_running(self.in_transaction).await?;
                return Err(DbError::cancelled());
            };

            let count = answer?;
            check_one_row(index, statement, count)?;
            counts.push(count);
        }

        Ok(counts)
    }

    /// Runs one edit; returns the rows it touched. `@@ROWCOUNT` counts this
    /// statement only, not rows changed by triggers, and works under NOCOUNT.
    async fn apply_one(&mut self, statement: &ParamStatement) -> DbResult<u64> {
        let params: Vec<&dyn ToSql> = statement.params.iter().map(|p| p as &dyn ToSql).collect();
        let sql = format!("{};\nSELECT CAST(@@ROWCOUNT AS bigint)", statement.sql);
        let row = self
            .client
            .query(sql.as_str(), &params)
            .await
            .map_err(to_error)?
            .into_row()
            .await
            .map_err(to_error)?;
        let count: Option<i64> = row.and_then(|row| row.get(0));
        Ok(count.unwrap_or(0).max(0) as u64)
    }

    async fn simple(&mut self, sql: &str) -> DbResult<()> {
        self.client
            .simple_query(sql)
            .await
            .map_err(to_error)?
            .into_results()
            .await
            .map_err(to_error)?;
        Ok(())
    }

    pub async fn fetch_value(&mut self, statement: &ParamStatement) -> DbResult<Option<String>> {
        let params: Vec<&dyn ToSql> = statement.params.iter().map(|p| p as &dyn ToSql).collect();
        let row = self
            .client
            .query(statement.sql.as_str(), &params)
            .await
            .map_err(to_error)?
            .into_row()
            .await
            .map_err(to_error)?;

        Ok(row.and_then(|row| {
            row.cells()
                .next()
                .and_then(|(_, data)| full_text(data).map(Cow::into_owned))
        }))
    }

    async fn strings(&mut self, sql: &str, params: &[&dyn ToSql]) -> DbResult<Vec<String>> {
        let rows = self
            .client
            .query(sql, params)
            .await
            .map_err(to_error)?
            .into_first_result()
            .await
            .map_err(to_error)?;

        Ok(rows
            .iter()
            .filter_map(|row| row.get::<&str, _>(0).map(str::to_owned))
            .collect())
    }
}

/// Whether the text of a view or routine makes it under its present name. The
/// server keeps the old text when it is renamed or moved to another schema.
fn creates(definition: &str, schema: &str, name: &str) -> bool {
    let mut rest = definition;
    let mut word = || {
        rest = strip_leading_comments(Engine::SqlServer, rest);
        let end = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
        let (word, after) = rest.split_at(end);
        rest = after;
        word.to_ascii_uppercase()
    };

    if word() != "CREATE" {
        return false;
    }

    let mut kind = word();

    if kind == "OR" {
        word();
        kind = word();
    }

    if !["VIEW", "PROC", "PROCEDURE", "FUNCTION"].contains(&kind.as_str()) {
        return false;
    }

    let mut names = Vec::new();

    loop {
        rest = strip_leading_comments(Engine::SqlServer, rest);
        let Some((name, after)) = leading_name(rest) else {
            return false;
        };
        names.push(name);
        rest = strip_leading_comments(Engine::SqlServer, after);

        match rest.strip_prefix('.') {
            Some(after) => rest = after,
            None => break,
        }
    }

    // Most databases do not tell upper and lower case apart.
    let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();

    match names.as_slice() {
        [found] => same(found, name) && same("dbo", schema),
        [found_schema, found] => same(found, name) && same(found_schema, schema),
        _ => false,
    }
}

/// A plain or quoted name at the start of the text, and what comes after it.
fn leading_name(sql: &str) -> Option<(String, &str)> {
    let close = match sql.chars().next()? {
        '[' => ']',
        '"' => '"',
        _ => {
            let end = sql
                .find(|c: char| !(c.is_alphanumeric() || "_@#$".contains(c)))
                .unwrap_or(sql.len());
            return (end > 0).then(|| (sql[..end].to_owned(), &sql[end..]));
        }
    };
    let mut name = String::new();
    let mut chars = sql.char_indices().skip(1).peekable();

    while let Some((at, c)) = chars.next() {
        if c != close {
            name.push(c);
        } else if chars.peek().is_some_and(|(_, next)| *next == close) {
            name.push(c);
            chars.next();
        } else {
            return Some((name, &sql[at + 1..]));
        }
    }

    None
}

/// `Row::get` panics on a value of another type, and a panic ends the app.
fn read<'a, T: FromSql<'a>>(row: &'a tiberius::Row, column: usize) -> DbResult<Option<T>> {
    row.try_get(column).map_err(to_error)
}

fn catalog_row(row: &tiberius::Row) -> CatalogRow {
    let name = |column: &tiberius::Column| column.name().to_owned();
    CatalogRow::new(
        row.cells()
            .map(|(column, data)| (name(column), full_text(data).map(Cow::into_owned))),
    )
}

/// Empty for NULL.
fn text(row: &tiberius::Row, column: usize) -> DbResult<String> {
    Ok(read::<&str>(row, column)?.unwrap_or_default().to_owned())
}

async fn open(request: &ConnectRequest) -> DbResult<(TdsClient, Arc<AtomicU64>)> {
    let connection = &request.connection;
    let mut config = Config::new();
    config.host(connection.host_name());
    config.port(connection.port);
    config.application_name(APPLICATION_NAME);

    let database = request.database();

    if !database.is_empty() {
        config.database(database);
    }

    config.authentication(AuthMethod::sql_server(
        &connection.user,
        request.password.as_deref().unwrap_or_default(),
    ));

    match connection.tls.mode {
        TlsMode::Off => config.encryption(EncryptionLevel::NotSupported),
        TlsMode::Verify => {
            config.encryption(EncryptionLevel::Required);

            if connection.tls.trust_server_cert {
                config.trust_cert();
            } else if connection.tls.ca_file.trim().eq_ignore_ascii_case("rds") {
                config.trust_cert_ca_bundle(RDS_BUNDLE_PEM.as_bytes().to_vec());
            } else if let Some(path) = &request.ca_path {
                config.trust_cert_ca(path.to_string_lossy());
            }

            if !connection.tls.cert_hostname.trim().is_empty() {
                config.hostname_in_certificate(connection.tls.cert_hostname.trim());
            }
        }
    }

    let tcp = TcpStream::connect((connection.host_name(), connection.port))
        .await
        .map_err(|e| DbError {
            unreachable: is_unreachable_tcp_error(e.kind()),
            ..DbError::new(format!("Cannot reach {}: {e}", connection.address()))
        })?;
    tcp.set_nodelay(true).map_err(|e| DbError::new(e.to_string()))?;

    let received = Arc::new(AtomicU64::new(0));
    let stream = Counted {
        stream: tcp,
        received: received.clone(),
    };
    let mut client = Client::connect(config, stream.compat_write()).await.map_err(to_error)?;

    client
        .simple_query("SET LOCK_TIMEOUT 5000;")
        .await
        .map_err(to_error)?
        .into_results()
        .await
        .map_err(to_error)?;

    Ok((client, received))
}

struct Chunk {
    range: std::ops::Range<usize>,
    kind: ChunkKind,
    can_limit_rows: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChunkKind {
    Rows,
    /// Reports the rows it changed.
    Counted,
    /// Changes the schema. Sent as a plain batch: under `sp_executesql` a
    /// `#temp` table would be dropped as soon as the call returns.
    Ddl,
}

/// Splits a GO batch into requests. Statements are sent one by one (to get
/// "rows affected") only when the batch is plain DML/DDL and queries; anything
/// with variables, blocks or procedures goes as one request.
fn split_batch(batch: &str) -> Vec<Chunk> {
    let whole = || {
        vec![Chunk {
            range: 0..batch.len(),
            kind: ChunkKind::Rows,
            can_limit_rows: false,
        }]
    };

    let dialect = sqlparser::dialect::MsSqlDialect {};
    let Ok(statements) = Parser::parse_sql(&dialect, batch) else {
        return whole();
    };

    if !statements.iter().all(is_simple) {
        return whole();
    }

    let mut chunks = Vec::new();

    for range in sqltext::split_statements(Engine::SqlServer, batch) {
        let text = &batch[range.clone()];
        let parsed = match Parser::parse_sql(&dialect, text) {
            Ok(parsed) => parsed,
            Err(_) => return whole(),
        };
        let can_limit_rows = matches!(parsed.as_slice(), [Statement::Query(query)]
            if query.for_clause.is_none() && matches!(query.body.as_ref(), SetExpr::Select(select) if select.into.is_none() && !select.from.is_empty()))
            && !text.contains("@@");
        chunks.push(Chunk {
            range,
            kind: parsed.first().map_or(ChunkKind::Rows, chunk_kind),
            can_limit_rows,
        });
    }

    chunks
}

fn is_simple(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Query(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Merge(_)
            | Statement::Truncate(_)
            | Statement::Drop { .. }
            | Statement::CreateTable(_)
            | Statement::AlterTable(_)
            | Statement::CreateIndex(_)
    )
}

fn chunk_kind(statement: &Statement) -> ChunkKind {
    let returns_rows = match statement {
        Statement::Query(_) => true,
        Statement::Insert(insert) => insert.returning.is_some() || insert.output.is_some(),
        Statement::Update(update) => update.output.is_some(),
        Statement::Delete(delete) => delete.output.is_some(),
        Statement::Merge(merge) => merge.output.is_some(),
        _ => return ChunkKind::Ddl,
    };

    if returns_rows {
        ChunkKind::Rows
    } else {
        ChunkKind::Counted
    }
}

pub(super) fn full_type_name(type_name: &str, max_length: i16, precision: u8, scale: u8) -> String {
    match type_name {
        "varchar" | "char" | "varbinary" | "binary" => {
            if max_length < 0 {
                format!("{type_name}(max)")
            } else {
                format!("{type_name}({max_length})")
            }
        }
        "nvarchar" | "nchar" => {
            if max_length < 0 {
                format!("{type_name}(max)")
            } else {
                format!("{type_name}({})", max_length / 2)
            }
        }
        "decimal" | "numeric" => format!("{type_name}({precision},{scale})"),
        "datetime2" | "datetimeoffset" | "time" => format!("{type_name}({scale})"),
        _ => type_name.to_owned(),
    }
}

fn column_meta(column: &tiberius::Column) -> ColumnMeta {
    let (type_name, kind) = match column.column_type() {
        ColumnType::Bit | ColumnType::Bitn => ("bit", ColKind::Bool),
        ColumnType::Int1 => ("tinyint", ColKind::Number),
        ColumnType::Int2 => ("smallint", ColKind::Number),
        ColumnType::Int4 => ("int", ColKind::Number),
        ColumnType::Int8 => ("bigint", ColKind::Number),
        ColumnType::Intn => ("int", ColKind::Number),
        ColumnType::Float4 => ("real", ColKind::Number),
        ColumnType::Float8 | ColumnType::Floatn => ("float", ColKind::Number),
        ColumnType::Money | ColumnType::Money4 => ("money", ColKind::Number),
        ColumnType::Decimaln | ColumnType::Numericn => ("decimal", ColKind::Number),
        ColumnType::Datetime | ColumnType::Datetimen => ("datetime", ColKind::DateTime),
        ColumnType::Datetime4 => ("smalldatetime", ColKind::DateTime),
        ColumnType::Daten => ("date", ColKind::DateTime),
        ColumnType::Timen => ("time", ColKind::DateTime),
        ColumnType::Datetime2 => ("datetime2", ColKind::DateTime),
        ColumnType::DatetimeOffsetn => ("datetimeoffset", ColKind::DateTime),
        ColumnType::Guid => ("uniqueidentifier", ColKind::Text),
        ColumnType::BigVarChar => ("varchar", ColKind::Text),
        ColumnType::BigChar => ("char", ColKind::Text),
        ColumnType::NVarchar => ("nvarchar", ColKind::Text),
        ColumnType::NChar => ("nchar", ColKind::Text),
        ColumnType::Text => ("text", ColKind::Text),
        ColumnType::NText => ("ntext", ColKind::Text),
        ColumnType::BigVarBin => ("varbinary", ColKind::Binary),
        ColumnType::BigBinary => ("binary", ColKind::Binary),
        ColumnType::Image => ("image", ColKind::Binary),
        ColumnType::Xml => ("xml", ColKind::Text),
        ColumnType::Udt => ("udt", ColKind::Other),
        ColumnType::SSVariant => ("sql_variant", ColKind::Other),
        ColumnType::Null => ("null", ColKind::Other),
    };

    ColumnMeta {
        name: column.name().to_owned(),
        type_name: type_name.to_owned(),
        kind,
    }
}

/// Display text for one cell; long text is cut at 4 KB.
pub fn cell_text<'a>(data: &'a ColumnData<'static>) -> Option<Cow<'a, str>> {
    match data {
        ColumnData::String(Some(text)) => Some(cut_long(text)),
        ColumnData::Xml(Some(xml)) => Some(Cow::Owned(cut_long(xml.as_ref().as_ref()).into_owned())),
        ColumnData::Binary(Some(bytes)) => Some(Cow::Owned(binary_preview(bytes))),
        other => full_text(other),
    }
}

/// A value for a file: uncut, and never a wrong or missing one.
fn file_text<'a>(
    column: ColumnType,
    data: &'a ColumnData<'static>,
    exact_money: bool,
) -> Result<Option<Cell<'a>>, String> {
    /// 2^39. From here on, floats are more than 0.0001 apart.
    const EXACT_MONEY: f64 = 549_755_813_888.0;

    match data {
        ColumnData::Binary(Some(bytes)) => return Ok(Some(Cell::Bytes(bytes))),
        // In a `sql_variant`, it can be money too.
        ColumnData::F64(Some(amount))
            if !exact_money
                && matches!(column, ColumnType::Money | ColumnType::Money4 | ColumnType::SSVariant)
                && amount.abs() >= EXACT_MONEY =>
        {
            return Err("this build cannot read such a large money value exactly. Cast it to decimal(19, 4).".into());
        }
        _ => {}
    }

    let text = full_text(data);
    let unreadable = text.is_none()
        && matches!(
            data,
            ColumnData::DateTime(Some(_))
                | ColumnData::SmallDateTime(Some(_))
                | ColumnData::DateTime2(Some(_))
                | ColumnData::Date(Some(_))
                | ColumnData::Time(Some(_))
                | ColumnData::DateTimeOffset(Some(_))
        );

    if unreadable {
        return Err("this date or time cannot be read.".into());
    }

    Ok(text.map(Cell::Text))
}

/// Display text for one cell, uncut.
pub fn full_text<'a>(data: &'a ColumnData<'static>) -> Option<Cow<'a, str>> {
    let owned = |text: String| Some(Cow::Owned(text));

    match data {
        ColumnData::U8(v) => v.and_then(|v| owned(v.to_string())),
        ColumnData::I16(v) => v.and_then(|v| owned(v.to_string())),
        ColumnData::I32(v) => v.and_then(|v| owned(v.to_string())),
        ColumnData::I64(v) => v.and_then(|v| owned(v.to_string())),
        ColumnData::F32(v) => v.and_then(|v| owned(v.to_string())),
        ColumnData::F64(v) => v.and_then(|v| owned(v.to_string())),
        ColumnData::Bit(v) => v.map(|v| Cow::Borrowed(if v { "1" } else { "0" })),
        ColumnData::String(v) => v.as_deref().map(Cow::Borrowed),
        ColumnData::Guid(v) => v.and_then(|g| owned(g.to_string().to_uppercase())),
        ColumnData::Binary(v) => v.as_ref().and_then(|b| owned(binary_preview(b))),
        ColumnData::Numeric(v) => v.and_then(|n| owned(numeric_text(n))),
        ColumnData::Xml(v) => v.as_ref().and_then(|x| owned(x.to_string())),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            let value = time::PrimitiveDateTime::from_sql(data).ok().flatten()?;
            let mut time = value.time();

            // `datetime` counts 1/300 s: show .003 as the server does, not
            // .003333333, which it would refuse to read back.
            if matches!(data, ColumnData::DateTime(_)) {
                let millis = (time.nanosecond() + 500_000) / 1_000_000;
                time = time.replace_nanosecond(millis * 1_000_000).unwrap_or(time);
            }

            owned(super::format_datetime(value.date(), time))
        }
        ColumnData::Date(_) => time::Date::from_sql(data)
            .ok()
            .flatten()
            .and_then(|d| owned(super::format_date(d))),
        ColumnData::Time(_) => time::Time::from_sql(data)
            .ok()
            .flatten()
            .and_then(|t| owned(super::format_time(t))),
        ColumnData::DateTimeOffset(_) => time::OffsetDateTime::from_sql(data)
            .ok()
            .flatten()
            .and_then(|t| owned(super::format_offset_datetime(t))),
    }
}

/// Exact text of a NUMERIC/DECIMAL from its integer value and scale; this
/// also covers precision past 28 digits, which `rust_decimal` cannot hold.
fn numeric_text(number: tiberius::numeric::Numeric) -> String {
    let value = number.value();
    let scale = usize::from(number.scale());
    let sign = if value < 0 { "-" } else { "" };
    let digits = value.unsigned_abs().to_string();

    if scale == 0 {
        return format!("{sign}{digits}");
    }

    let padded = format!("{digits:0>width$}", width = scale + 1);
    let (whole, fraction) = padded.split_at(padded.len() - scale);
    format!("{sign}{whole}.{fraction}")
}

pub(crate) fn to_error(error: tiberius::error::Error) -> DbError {
    match error {
        tiberius::error::Error::Server(token) => DbError {
            message: format!(
                "Msg {}, Level {}, State {}, Line {}\n{}",
                token.code(),
                token.class(),
                token.state(),
                token.line(),
                token.message()
            ),
            line: if token.line() > 0 { Some(token.line()) } else { None },
            lost: false,
            unreachable: false,
        },
        tiberius::error::Error::Io { kind, message } => DbError::lost(format!("Connection lost ({kind:?}): {message}")),
        other => {
            let text = other.to_string();
            let lost = text.contains("poison") || text.contains("closed");
            DbError {
                message: text,
                line: None,
                lost,
                unreachable: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_that_was_rounded_is_refused() {
        let text = |column, amount: f64, exact| match file_text(column, &ColumnData::F64(Some(amount)), exact) {
            Ok(Some(Cell::Text(text))) => Some(text.into_owned()),
            Ok(_) => panic!("no text"),
            Err(_) => None,
        };
        // As the original driver reads it.
        let money = |units: i64| units as f64 / 1e4;
        let last = 5_497_558_138_879_999;

        for column in [ColumnType::Money, ColumnType::SSVariant] {
            assert_eq!(text(column, money(last), false).unwrap(), "549755813887.9999");
            assert_eq!(text(column, money(-last), false).unwrap(), "-549755813887.9999");
            assert_eq!(text(column, money(last + 1), false), None);
            assert_eq!(text(column, money(-last - 1), false), None);
        }

        assert_eq!(money(6_000_000_000_000_002), money(6_000_000_000_000_003), "why");
        // A real float, with a driver that reads money exactly.
        assert_eq!(text(ColumnType::SSVariant, 6e11, true).unwrap(), "600000000000");
        assert_eq!(text(ColumnType::Floatn, 6e11, false).unwrap(), "600000000000");
    }

    #[test]
    fn a_date_that_cannot_be_read_is_not_left_empty() {
        let never = ColumnData::Date(Some(tiberius::time::Date::new(u32::MAX >> 8)));
        assert!(file_text(ColumnType::Daten, &never, true).is_err());
        assert!(matches!(
            file_text(ColumnType::Daten, &ColumnData::Date(None), true),
            Ok(None)
        ));
    }

    #[tokio::test]
    async fn waits_only_while_the_server_keeps_sending() {
        let received = AtomicU64::new(0);
        let ms = Duration::from_millis;
        let slow = async {
            for _ in 0..20 {
                tokio::time::sleep(ms(20)).await;
                received.fetch_add(1, Ordering::Relaxed);
            }
            7
        };
        // Takes longer than the pause, but data keeps coming.
        assert_eq!(while_receiving(slow, &received, ms(150), ms(10_000)).await, Some(7));

        let silent = std::future::pending::<()>();
        assert_eq!(while_receiving(silent, &received, ms(50), ms(10_000)).await, None);

        let endless = async {
            loop {
                tokio::time::sleep(ms(5)).await;
                received.fetch_add(1, Ordering::Relaxed);
            }
        };
        assert_eq!(while_receiving::<()>(endless, &received, ms(50), ms(150)).await, None);
    }

    #[test]
    fn formats_cells() {
        assert_eq!(cell_text(&ColumnData::I32(None)), None);
        assert_eq!(cell_text(&ColumnData::String(Some("".into()))).as_deref(), Some(""));
        assert_eq!(cell_text(&ColumnData::Bit(Some(true))).as_deref(), Some("1"));
        assert_eq!(
            cell_text(&ColumnData::Binary(Some(vec![1u8, 2, 255].into()))).as_deref(),
            Some("0x0102FF")
        );
        let long = "x".repeat(5000);
        assert!(
            cell_text(&ColumnData::String(Some(long.into())))
                .unwrap()
                .ends_with(crate::result::CUT_MARK)
        );
        assert_eq!(
            cell_text(&ColumnData::String(Some("日本 🚀".into()))).as_deref(),
            Some("日本 🚀")
        );
    }

    #[test]
    fn formats_numerics_exactly() {
        use tiberius::numeric::Numeric;

        assert_eq!(numeric_text(Numeric::new_with_scale(1250, 2)), "12.50");
        assert_eq!(numeric_text(Numeric::new_with_scale(-5, 3)), "-0.005");
        assert_eq!(numeric_text(Numeric::new_with_scale(42, 0)), "42");
        let big = 12_345_678_901_234_567_890_123_456_789_012_345_678i128;
        assert_eq!(
            numeric_text(Numeric::new_with_scale(big, 0)),
            "12345678901234567890123456789012345678"
        );
    }

    #[test]
    fn splits_simple_batches_by_statement() {
        let chunks = split_batch("SELECT 1; UPDATE t SET a = 1 WHERE b = 2; INSERT INTO t VALUES (1)");
        let kinds: Vec<_> = chunks.iter().map(|c| c.kind).collect();
        assert_eq!(kinds, [ChunkKind::Rows, ChunkKind::Counted, ChunkKind::Counted]);
        assert_eq!(split_batch("CREATE TABLE #t (a int)")[0].kind, ChunkKind::Ddl);
    }

    #[test]
    fn keeps_variable_batches_whole() {
        let chunks = split_batch("DECLARE @x int = 1; SELECT @x;");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].kind, ChunkKind::Rows);
    }

    #[test]
    fn notices_a_definition_with_an_old_name() {
        for text in [
            "CREATE VIEW dbo.v AS SELECT 1 AS a",
            "create view v as select 1 as a",
            "-- note\r\n/* v2 */ CREATE /* x */ OR ALTER\nVIEW [dbo] . [v]\nAS SELECT 1 AS a",
            "CREATE VIEW \"DBO\".V(a) AS SELECT 1",
        ] {
            assert!(creates(text, "dbo", "v"), "{text}");
            assert!(!creates(text, "dbo", "v2"), "{text}");
            assert!(!creates(text, "other", "v"), "{text}");
        }

        assert!(creates(
            "CREATE PROC [we ]]ird].[p \"é] AS SELECT 1",
            "we ]ird",
            "p \"é"
        ));
        assert!(creates("CREATE FUNCTION s.f_1(@x int) RETURNS int", "s", "f_1"));

        for text in [
            "",
            "CREATE",
            "CREATE VIEW",
            "CREATE VIEW [v",
            "CREATE TRIGGER v",
            "ALTER VIEW v",
            "CREATE VIEW a.dbo.v AS",
        ] {
            assert!(!creates(text, "dbo", "v"), "{text}");
        }
    }

    #[test]
    fn names_types() {
        assert_eq!(full_type_name("nvarchar", 100, 0, 0), "nvarchar(50)");
        assert_eq!(full_type_name("varchar", -1, 0, 0), "varchar(max)");
        assert_eq!(full_type_name("decimal", 9, 18, 2), "decimal(18,2)");
        assert_eq!(full_type_name("datetime2", 7, 23, 3), "datetime2(3)");
        assert_eq!(full_type_name("datetime", 8, 23, 3), "datetime");
    }
}
