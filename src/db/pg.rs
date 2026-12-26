//! PostgreSQL through tokio-postgres, TLS through the Windows certificate store.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, DuplexStream};
use tokio::net::TcpStream;
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres::types::{FromSql, ToSql, Type};
use tokio_postgres::{AsyncMessage, Client, Row, SimpleQueryMessage, SimpleQueryStream};
use tokio_util::sync::CancellationToken;

use super::script::{self, CatalogRow, PostgresTable};
use super::{
    APPLICATION_NAME, BUDGET_SPENT, Budget, Collector, ColumnInfo, ConnectRequest, DbError, DbObject, DbResult,
    EDITS_NOT_UNDONE, ExecEvent, ExecOptions, ForeignKey, IndexInfo, NO_COLUMNS, NO_PLAN, OBJECT_GONE, ONE_RESULT,
    OPEN_TRANSACTION, ObjectKind, ParamStatement, Routine, RoutineKind, ScriptOf, Sink, TABLE_GONE, TableDetail,
    TxVerb, check_one_row, connection_number, is_unreachable_tcp_error, left_out, mentions_transaction_control,
    not_undone, own_savepoint, save_edits, settle, statement_label, transaction_verb,
};
use crate::config::{Engine, TlsMode};
use crate::csv_file::{Cell, CsvOut};
use crate::plan::{self, Plan};
use crate::result::{Capped, ColKind, ColumnMeta, cut_long, hex_preview};
use crate::{guard, sqltext};

/// How long to wait for a stopped query's last messages before giving up on
/// the connection.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

const DID_NOT_STOP: &str = "The query did not stop in time, so the connection was closed. Run again to reconnect.";

/// SQLSTATE of any command sent to a failed transaction that is still open.
const FAILED_TRANSACTION: &str = "25P02";
/// SQLSTATE of a SAVEPOINT outside a transaction.
const NO_TRANSACTION: &str = "SQLSTATE: 25P01";

pub struct Conn {
    client: Client,
    /// The server that answered, out of all the addresses of its host name.
    address: SocketAddr,
    host: String,
    tls: Box<Tls>,
    notices: Arc<Mutex<Notices>>,
    in_transaction: bool,
    number: u64,
    /// The major version, or 0 when the server does not say.
    version: u32,
}

const MAX_NOTICES: usize = 1_000;
const MAX_NOTICE_BYTES: usize = 1024 * 1024;

/// Notices of the running statement. A function can send one for every row.
#[derive(Default)]
struct Notices {
    kept: Vec<String>,
    bytes: usize,
    left_out: usize,
}

impl Notices {
    fn push(&mut self, notice: String) {
        if self.kept.len() == MAX_NOTICES || self.bytes + notice.len() > MAX_NOTICE_BYTES {
            self.left_out += 1;
        } else {
            self.bytes += notice.len();
            self.kept.push(notice);
        }
    }
}

/// How one statement ended when it did not fail.
enum Ended {
    Complete,
    /// It ran to its end, but its result cannot be shown.
    Unreadable(DbError),
    Stopped(Capped),
}

impl Conn {
    pub async fn connect(request: &ConnectRequest) -> DbResult<(Conn, String)> {
        let connection = &request.connection;
        let mut config = tokio_postgres::Config::new();
        config
            .host(connection.host_name())
            .port(connection.port)
            .user(&connection.user)
            .application_name(APPLICATION_NAME)
            .connect_timeout(request.timeout)
            .keepalives(true);

        let database = request.database();

        if !database.is_empty() {
            config.dbname(database);
        }

        if let Some(password) = &request.password {
            config.password(password);
        }

        config.ssl_mode(match connection.tls.mode {
            TlsMode::Off => tokio_postgres::config::SslMode::Disable,
            TlsMode::Verify => tokio_postgres::config::SslMode::Require,
        });

        let cert_hostname = connection.tls.cert_hostname.trim();
        let tls = Tls {
            connector: tls_connector(request)?,
            domain: (!cert_hostname.is_empty()).then(|| cert_hostname.to_owned()),
        };
        let host = connection.host_name().to_owned();
        let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), connection.port))
            .await
            .map_err(|e| DbError {
                unreachable: is_unreachable_tcp_error(e.kind()),
                ..DbError::new(format!("Cannot find {host}: {e}"))
            })?
            .collect();
        let mut connected = Err(DbError::new(format!("Cannot find {host}: it has no address")));

        for address in addresses {
            let mut config = config.clone();
            config.hostaddr(address.ip());
            connected = match config.connect(tls.clone()).await {
                Ok((client, socket)) => Ok((client, socket, address)),
                Err(error) => {
                    let unreachable = std::error::Error::source(&error)
                        .and_then(|source| source.downcast_ref::<std::io::Error>())
                        .is_some_and(|io| is_unreachable_tcp_error(io.kind()));
                    Err(DbError {
                        unreachable,
                        ..to_error(error, None)
                    })
                }
            };

            if !connected.as_ref().is_err_and(|e| e.unreachable) {
                break;
            }
        }

        let (client, mut socket, address) = connected?;

        let notices = Arc::new(Mutex::new(Notices::default()));
        let received = notices.clone();
        tokio::spawn(async move {
            let mut messages = futures_util::stream::poll_fn(move |cx| socket.poll_message(cx));

            while let Some(message) = messages.next().await {
                match message {
                    Ok(AsyncMessage::Notice(notice)) => {
                        let text = format!("{}: {}", notice.severity(), notice.message());
                        received.lock().unwrap().push(text);
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        let mut conn = Conn {
            client,
            address,
            host,
            tls: Box::new(tls),
            notices,
            in_transaction: false,
            number: connection_number(),
            version: 0,
        };
        let version = conn.scalar("SHOW server_version").await?.unwrap_or_default();
        conn.version = major_version(&version);
        let short = version.split_whitespace().next().unwrap_or("").to_owned();
        Ok((conn, format!("PostgreSQL {short}")))
    }

    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    pub fn number(&self) -> u64 {
        self.number
    }

    /// This client never reopens its connection by itself.
    pub fn take_lost_transaction(&mut self) -> bool {
        false
    }

    pub fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    pub async fn ping(&mut self) -> DbResult<()> {
        if self.client.is_closed() {
            return Err(DbError::lost("Connection closed."));
        }

        self.client
            .simple_query("SELECT 1")
            .await
            .map_err(|e| to_error(e, None))?;
        Ok(())
    }

    pub async fn begin(&mut self) -> DbResult<()> {
        self.simple("BEGIN").await?;
        self.in_transaction = true;
        Ok(())
    }

    pub async fn commit(&mut self) -> DbResult<()> {
        self.refuse_failed_commit().await?;
        self.simple("COMMIT").await?;
        self.in_transaction = false;
        Ok(())
    }

    pub async fn rollback(&mut self) -> DbResult<()> {
        self.simple("ROLLBACK").await?;
        self.in_transaction = false;
        Ok(())
    }

    /// The server answers COMMIT on a failed transaction by rolling back,
    /// without an error. Say so instead of reporting a commit.
    async fn refuse_failed_commit(&mut self) -> DbResult<()> {
        match self.scalar("SELECT 1").await {
            Err(error) if error.message.contains(FAILED_TRANSACTION) => {
                self.rollback().await?;
                Err(DbError::new(
                    "An earlier error had already failed this transaction, so it was rolled back. Nothing was committed.",
                ))
            }
            Err(error) if error.lost => Err(error),
            _ => Ok(()),
        }
    }

    /// Returns once the server has acted on the cancel. Until then it could
    /// still stop whatever this connection runs next.
    async fn cancel_on_server(&self) {
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, self.send_cancel()).await;
    }

    async fn send_cancel(&self) -> Option<()> {
        let mut server = TcpStream::connect(self.address).await.ok()?;
        server.set_nodelay(true).ok()?;
        let mut tls = Tls::clone(&self.tls);
        let tls = MakeTlsConnect::<DuplexStream>::make_tls_connect(&mut tls, &self.host).ok()?;

        // The driver drops its stream as soon as the request is written, so it
        // gets one end of a pipe and the socket stays with us.
        let (near, mut far) = tokio::io::duplex(16 * 1024);
        let token = self.client.cancel_token();
        let (sent, _) = tokio::join!(
            token.cancel_query_raw(near, tls),
            tokio::io::copy_bidirectional(&mut far, &mut server),
        );
        sent.ok()?;

        // The server closes the connection after it has signalled the session.
        let mut rest = [0; 256];
        while server.read(&mut rest).await.ok()? > 0 {}
        Some(())
    }

    pub async fn simple(&mut self, sql: &str) -> DbResult<()> {
        self.client.batch_execute(sql).await.map_err(|e| to_error(e, Some(sql)))
    }

    async fn scalar(&mut self, sql: &str) -> DbResult<Option<String>> {
        let messages = self
            .client
            .simple_query(sql)
            .await
            .map_err(|e| to_error(e, Some(sql)))?;

        for message in messages {
            if let SimpleQueryMessage::Row(row) = message {
                let value = row.try_get(0).map_err(|e| to_error(e, Some(sql)))?;
                return Ok(value.map(str::to_owned));
            }
        }

        Ok(None)
    }

    pub async fn execute(
        &mut self,
        sql: &str,
        options: &ExecOptions,
        mut sink: Sink<'_>,
        cancel: &CancellationToken,
    ) -> DbResult<()> {
        if options.read_only {
            super::check_starts(Engine::Postgres, sql)?;
        }

        // Read-only connections: every batch runs in its own read-only
        // transaction, so the server refuses writes hidden in functions. This
        // works per transaction, so it also holds behind PgBouncer.
        if options.read_only {
            self.simple("BEGIN TRANSACTION READ ONLY").await?;
        }

        let outcome = self.run_statements(sql, options, &mut sink, cancel).await;
        let outcome = outcome.map_err(|mut error| {
            error.lost |= self.client.is_closed();
            error
        });
        let lost = outcome.as_ref().is_err_and(|e| e.lost);

        if options.read_only && !lost {
            let end = if outcome.is_ok() { "COMMIT" } else { "ROLLBACK" };
            let ended = self.simple(end).await;

            if outcome.is_ok() {
                ended?;
            }
        } else if !options.read_only
            && !lost
            && (mentions_transaction_control(Engine::Postgres, sql) || (self.in_transaction && outcome.is_err()))
        {
            self.sync_transaction_state().await;
        }

        self.forward_notices(&mut sink);
        outcome
    }

    /// Asks the server whether a transaction block is open: inside one,
    /// `now()` is the block's start, not this statement's.
    async fn sync_transaction_state(&mut self) {
        match self.scalar("SELECT now() <> statement_timestamp()").await {
            Ok(value) => self.in_transaction = value.as_deref() == Some("t"),
            Err(error) => {
                if error.message.contains(FAILED_TRANSACTION) {
                    self.in_transaction = true;
                }
            }
        }
    }

    async fn run_statements(
        &mut self,
        sql: &str,
        options: &ExecOptions,
        sink: &mut Sink<'_>,
        cancel: &CancellationToken,
    ) -> DbResult<()> {
        let ranges = sqltext::split_statements(Engine::Postgres, sql);
        let mut budget = Budget::new(options);
        let mut user_transaction = self.in_transaction && !options.read_only;
        let mut savepoint_open = false;
        let mut outcome = Ok(());

        for (index, range) in ranges.iter().enumerate() {
            if cancel.is_cancelled() {
                outcome = Err(DbError::cancelled());
                break;
            }

            let text = &sql[range.clone()];
            let first_line = sqltext::line_of(sql, range.start);
            let verb = transaction_verb(Engine::Postgres, text);

            // Inside the user's transaction a failed or stopped statement
            // aborts the whole transaction; a savepoint keeps the rest of it.
            let guarded = user_transaction && verb.is_none();

            if guarded {
                let open = if savepoint_open {
                    "RELEASE SAVEPOINT jbdb_stmt; SAVEPOINT jbdb_stmt"
                } else {
                    "SAVEPOINT jbdb_stmt"
                };

                if let Err(error) = self.simple(open).await {
                    outcome = Err(error);
                    break;
                }

                savepoint_open = true;
            } else if savepoint_open {
                if let Err(error) = self.simple("RELEASE SAVEPOINT jbdb_stmt").await {
                    outcome = Err(error);
                    break;
                }

                savepoint_open = false;
            }

            let ended = if user_transaction && verb == Some(TxVerb::End) {
                self.run_transaction_end(text, &mut budget, sink, cancel).await
            } else {
                self.run_one(text, &mut budget, sink, cancel).await
            };
            self.forward_notices(sink);

            let lost = ended.as_ref().is_err_and(|e| e.lost) || self.client.is_closed();
            let stopped = !matches!(ended, Ok(Ended::Complete | Ended::Unreadable(_)));

            if stopped && !lost {
                if guarded {
                    let _ = self
                        .simple("ROLLBACK TO SAVEPOINT jbdb_stmt; RELEASE SAVEPOINT jbdb_stmt")
                        .await;
                    savepoint_open = false;
                } else if options.read_only && ended.is_ok() && index + 1 < ranges.len() {
                    // The stop aborted the read-only transaction: start a new one.
                    if let Err(error) = self.simple("ROLLBACK; BEGIN TRANSACTION READ ONLY").await {
                        outcome = Err(error);
                        break;
                    }
                }
            }

            match ended {
                Ok(Ended::Complete) => match verb {
                    Some(TxVerb::Begin) => user_transaction = !options.read_only,
                    Some(TxVerb::End) => user_transaction = false,
                    _ => {}
                },
                Ok(Ended::Unreadable(error)) => {
                    outcome = Err(error.with_line_offset(first_line));
                    break;
                }
                Ok(Ended::Stopped(Capped::ByteBudget)) => {
                    if index + 1 < ranges.len() {
                        sink(ExecEvent::Message(BUDGET_SPENT.into()));
                    }

                    break;
                }
                Ok(Ended::Stopped(_)) => {}
                Err(error) => {
                    outcome = Err(error.with_line_offset(first_line));
                    break;
                }
            }
        }

        if savepoint_open && !outcome.as_ref().is_err_and(|e| e.lost) && !self.client.is_closed() {
            let released = self.simple("RELEASE SAVEPOINT jbdb_stmt").await;

            if outcome.is_ok() {
                outcome = released;
            }
        }

        if !options.read_only {
            self.in_transaction = user_transaction;
        }

        outcome
    }

    async fn run_transaction_end(
        &mut self,
        text: &str,
        budget: &mut Budget,
        sink: &mut Sink<'_>,
        cancel: &CancellationToken,
    ) -> DbResult<Ended> {
        let first = sqltext::strip_leading_comments(Engine::Postgres, text).get(..3);

        if first.is_some_and(|w| w.eq_ignore_ascii_case("com") || w.eq_ignore_ascii_case("end")) {
            self.refuse_failed_commit().await?;
        }

        self.run_one(text, budget, sink, cancel).await
    }

    async fn run_one(
        &mut self,
        text: &str,
        budget: &mut Budget,
        sink: &mut Sink<'_>,
        cancel: &CancellationToken,
    ) -> DbResult<Ended> {
        let types = self.column_types(text, cancel).await?;
        let stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DbError::cancelled()),
            stream = self.client.simple_query_raw(text) => stream.map_err(|e| to_error(e, Some(text)))?,
        };

        let mut stream = Box::pin(stream);
        let mut collector: Option<Collector> = None;
        let mut column_kinds: Vec<ColKind> = Vec::new();
        let mut capped = None;
        let mut interrupted = false;
        let mut unreadable = None;
        // Cutting a write short would undo it, or not, depending on timing. It
        // runs to its end instead, and the rows past the limit are dropped.
        let mut runs_on = false;
        let mut failure = None;

        loop {
            let due = collector.as_ref().and_then(Collector::flush_due);
            let message = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    interrupted = true;
                    break;
                }
                message = stream.next() => message,
                _ = super::sleep_until(due) => {
                    if let Some(active) = collector.as_mut() {
                        active.flush(sink);
                    }

                    continue;
                }
            };

            match message {
                None => break,
                Some(Ok(SimpleQueryMessage::RowDescription(columns))) => {
                    if let Some(done) = collector.take() {
                        budget.finish(done, sink, None);
                    }

                    let metas: Vec<ColumnMeta> = columns
                        .iter()
                        .enumerate()
                        .map(|(i, c)| match types.get(i) {
                            Some(ty) => column_meta(c.name(), ty),
                            None => ColumnMeta {
                                name: c.name().to_owned(),
                                type_name: "text".into(),
                                kind: ColKind::Text,
                            },
                        })
                        .collect();
                    column_kinds = metas.iter().map(|m| m.kind).collect();
                    collector = Some(budget.start(sink, metas));
                }
                Some(Ok(SimpleQueryMessage::Row(row))) => {
                    let Some(active) = collector.as_mut() else {
                        continue;
                    };

                    if runs_on {
                        continue;
                    }

                    if let Some(bad) = (0..row.len()).find(|&i| row.try_get(i).is_err()) {
                        unreadable = Some(not_utf8(row.columns()[bad].name()));
                        runs_on = !reads_only(text);

                        if runs_on {
                            continue;
                        }

                        break;
                    }

                    let cells = (0..row.len()).map(|i| {
                        row.try_get(i)
                            .ok()
                            .flatten()
                            .map(|v| cell_text(v, column_kinds.get(i).copied().unwrap_or(ColKind::Text)))
                    });

                    if let Some(reason) = active.push(sink, cells) {
                        capped = Some(reason);
                        runs_on = !reads_only(text);

                        if !runs_on {
                            break;
                        }
                    }
                }
                Some(Ok(SimpleQueryMessage::CommandComplete(count))) => match collector.take() {
                    Some(done) => budget.finish(done, sink, capped),
                    None => sink(ExecEvent::Affected {
                        statement: statement_label(Engine::Postgres, text),
                        rows: count,
                    }),
                },
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    failure = Some(to_error(error, Some(text)));
                    break;
                }
            }
        }

        if let Some(done) = collector.take() {
            budget.finish(done, sink, capped);
        }

        let cut_short = !runs_on && (capped.is_some() || unreadable.is_some());

        if cut_short || interrupted {
            // Stop the server-side query now, then read what is left so the
            // cancel cannot reach a later statement.
            self.stop(stream.as_mut()).await?;
        }

        if interrupted {
            return Err(DbError::cancelled());
        }

        match (failure, unreadable, capped) {
            (Some(error), _, _) => Err(error),
            (None, Some(mut error), _) if runs_on => {
                error.message = format!("The statement ran, but its result cannot be shown. {}", error.message);
                Ok(Ended::Unreadable(error))
            }
            (None, Some(error), _) => Err(error),
            (None, None, Some(capped)) if !runs_on => Ok(Ended::Stopped(capped)),
            (None, None, _) => Ok(Ended::Complete),
        }
    }

    /// Prepares the statement, which gives its column types without running it.
    async fn column_types(&self, text: &str, cancel: &CancellationToken) -> DbResult<Vec<Type>> {
        let prepared = self.answer(self.client.prepare(text), text, cancel).await?;
        Ok(prepared.columns().iter().map(|c| c.type_().clone()).collect())
    }

    /// Waits for the answer to one request, and stops the server on a cancel.
    async fn answer<T>(
        &self,
        request: impl Future<Output = Result<T, tokio_postgres::Error>>,
        text: &str,
        cancel: &CancellationToken,
    ) -> DbResult<T> {
        if cancel.is_cancelled() {
            return Err(DbError::cancelled());
        }

        tokio::pin!(request);

        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                // It can be waiting for a lock. Until the server answers,
                // every later command would wait behind it.
                self.cancel_on_server().await;

                Err(match tokio::time::timeout(DRAIN_TIMEOUT, request).await {
                    Ok(Err(error)) if self.client.is_closed() => to_error(error, Some(text)),
                    Ok(_) => DbError::cancelled(),
                    Err(_) => DbError::lost(DID_NOT_STOP),
                })
            }
            done = &mut request => done.map_err(|e| to_error(e, Some(text))),
        }
    }

    pub async fn explain(&mut self, sql: &str, cancel: &CancellationToken) -> DbResult<Plan> {
        // Only inside a transaction does the server accept a savepoint. BEGIN
        // would only warn there, and the ROLLBACK below would end the user's.
        let savepoint = own_savepoint();

        match settle(self.simple(&format!("SAVEPOINT {savepoint}")), cancel).await {
            Ok(()) => {
                self.in_transaction = true;
                settle(self.simple(&format!("RELEASE SAVEPOINT {savepoint}")), cancel).await?;
                return Err(DbError::new(OPEN_TRANSACTION));
            }
            Err(error) if error.message.contains(NO_TRANSACTION) => self.in_transaction = false,
            Err(error) if error.message.contains(FAILED_TRANSACTION) => {
                self.in_transaction = true;
                return Err(DbError::new(OPEN_TRANSACTION));
            }
            Err(error) => return Err(error),
        }

        // The server calls some functions while it plans, and one that is
        // marked IMMUTABLE can still try to write.
        settle(self.simple("BEGIN READ ONLY"), cancel).await?;
        let settings = "SET LOCAL lock_timeout = '5s'; SET LOCAL client_encoding = 'UTF8'";
        let outcome = match settle(self.simple(settings), cancel).await {
            Ok(()) => self.ask_plan(sql, cancel).await,
            Err(error) => Err(error),
        };
        *self.notices.lock().unwrap() = Notices::default();

        if self.client.is_closed() || outcome.as_ref().is_err_and(|e| e.lost) {
            return Err(DbError {
                lost: true,
                ..outcome.err().unwrap_or_else(|| DbError::lost("Connection closed."))
            });
        }

        settle(self.simple("ROLLBACK"), cancel).await.map_err(|error| {
            let reason = "The connection was closed, because the plan could not be undone";
            not_undone(reason, &error, &outcome)
        })?;
        outcome
    }

    /// A simple query could hold a second statement, which the server would
    /// run. It prepares only one.
    async fn ask_plan(&self, sql: &str, cancel: &CancellationToken) -> DbResult<Plan> {
        let text = format!("EXPLAIN (FORMAT JSON) {sql}");
        let statement = self.answer(self.client.prepare(&text), &text, cancel).await?;

        if !statement.params().is_empty() {
            return Err(DbError::new("Replace $1 and the like with values first."));
        }

        let rows = self.answer(self.client.query(&statement, &[]), &text, cancel).await?;
        let [row] = rows.as_slice() else {
            return Err(DbError::new(NO_PLAN));
        };
        let JsonText(json) = read(row, 0)?;
        Ok(plan::postgres(json))
    }

    /// Stops the running query and reads what is left of it.
    async fn stop(&self, mut stream: Pin<&mut SimpleQueryStream>) -> DbResult<()> {
        self.cancel_on_server().await;
        let drain = async {
            while let Some(message) = stream.next().await {
                if let Err(error) = message {
                    let error = to_error(error, None);
                    return if error.lost { Err(error) } else { Ok(()) };
                }
            }

            Ok(())
        };

        tokio::time::timeout(DRAIN_TIMEOUT, drain)
            .await
            .unwrap_or_else(|_| Err(DbError::lost(DID_NOT_STOP)))
    }

    pub async fn export(&mut self, sql: &str, out: &mut CsvOut, cancel: &CancellationToken) -> DbResult<()> {
        // The server knows whether a transaction is open: only then does it
        // accept a savepoint.
        let savepoint = own_savepoint();
        let inside = match settle(self.simple(&format!("SAVEPOINT {savepoint}")), cancel).await {
            Ok(()) => true,
            Err(error) if error.message.contains(NO_TRANSACTION) => false,
            Err(error) => return Err(error),
        };
        self.in_transaction = inside;

        let undo = if inside {
            format!("ROLLBACK TO SAVEPOINT {savepoint}; RELEASE SAVEPOINT {savepoint}")
        } else {
            settle(self.simple("BEGIN READ ONLY"), cancel).await?;
            "ROLLBACK".to_owned()
        };

        // They last until the rollback.
        let settings = "SET LOCAL transaction_read_only = on; SET LOCAL bytea_output = 'hex'; \
                        SET LOCAL client_encoding = 'UTF8'";
        let outcome = match settle(self.simple(settings), cancel).await {
            Ok(()) => self.export_rows(sql, inside, out, cancel).await,
            Err(error) => Err(error),
        };
        *self.notices.lock().unwrap() = Notices::default();

        if self.client.is_closed() || outcome.as_ref().is_err_and(|e| e.lost) {
            return Err(DbError {
                lost: true,
                ..outcome.err().unwrap_or_else(|| DbError::lost("Connection closed."))
            });
        }

        settle(self.simple(&undo), cancel).await.map_err(|error| {
            DbError::lost(format!(
                "The connection was closed, because the export could not be undone: {}",
                error.message
            ))
        })?;
        outcome
    }

    async fn export_rows(
        &self,
        sql: &str,
        in_transaction: bool,
        out: &mut CsvOut,
        cancel: &CancellationToken,
    ) -> DbResult<()> {
        let types = self.column_types(sql, cancel).await?;
        let stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DbError::cancelled()),
            stream = self.client.simple_query_raw(sql) => stream.map_err(|e| to_error(e, Some(sql)))?,
        };
        let mut stream = Box::pin(stream);
        let mut kinds: Vec<ColKind> = Vec::new();

        loop {
            let message = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                message = stream.next() => message,
                _ = out.writer_failed() => if out.read_on(in_transaction) { continue } else { break },
            };

            let written = match message {
                Some(Ok(_)) if out.failure().is_some() => Ok(()),
                None if out.failure().is_some() => return Err(DbError::cancelled()),
                None if out.started() => return Ok(()),
                None => return Err(DbError::new(NO_COLUMNS)),
                Some(Ok(SimpleQueryMessage::RowDescription(_))) if out.started() => Err(out.fail(ONE_RESULT)),
                Some(Ok(SimpleQueryMessage::RowDescription(columns))) if columns.is_empty() => {
                    Err(out.fail(NO_COLUMNS))
                }
                Some(Ok(SimpleQueryMessage::RowDescription(columns))) => {
                    kinds = types.iter().map(|ty| column_meta("", ty).kind).collect();
                    kinds.resize(columns.len(), ColKind::Text);
                    out.start(columns.iter().map(|c| c.name()));
                    Ok(())
                }
                Some(Ok(SimpleQueryMessage::Row(row))) => {
                    out.row(cancel, |i| match row.try_get(i) {
                        Ok(value) => Ok(value.map(|v| full_text(v, kinds[i]))),
                        Err(_) => Err("this text is not UTF-8.".to_owned()),
                    })
                    .await
                }
                Some(Ok(_)) => Ok(()),
                Some(Err(error)) => return Err(to_error(error, Some(sql))),
            };

            if written.is_err() && !out.read_on(in_transaction) {
                break;
            }
        }

        self.stop(stream.as_mut()).await?;
        Err(DbError::cancelled())
    }

    fn forward_notices(&mut self, sink: &mut Sink<'_>) {
        let notices = std::mem::take(&mut *self.notices.lock().unwrap());

        for notice in notices.kept {
            sink(ExecEvent::Message(notice));
        }

        match notices.left_out {
            0 => {}
            1 => sink(ExecEvent::Message("1 more message was left out.".into())),
            n => sink(ExecEvent::Message(format!("{n} more messages were left out."))),
        }
    }

    pub async fn list_databases(&mut self) -> DbResult<Vec<String>> {
        self.strings(
            "SELECT datname FROM pg_database WHERE NOT datistemplate AND datallowconn ORDER BY datname",
            &[],
        )
        .await
    }

    pub async fn list_schemas(&mut self) -> DbResult<Vec<String>> {
        self.strings(
            "SELECT nspname::text FROM pg_namespace \
             WHERE nspname NOT LIKE 'pg\\_%' AND nspname <> 'information_schema' \
             ORDER BY CASE WHEN nspname = 'public' THEN 0 ELSE 1 END, nspname",
            &[],
        )
        .await
    }

    pub async fn list_objects(&mut self, schema: &str) -> DbResult<Vec<DbObject>> {
        let rows = self
            .client
            .query(
                "SELECT c.relname::text, c.relkind::text, \
                   CASE WHEN c.relkind IN ('r', 'p', 'm') AND c.reltuples >= 0 THEN c.reltuples::bigint END \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
                 ORDER BY c.relname",
                &[&schema],
            )
            .await
            .map_err(|e| to_error(e, None))?;

        rows.iter()
            .map(|row| {
                let kind: String = read(row, 1)?;
                Ok(DbObject {
                    name: read(row, 0)?,
                    kind: if kind == "v" || kind == "m" {
                        ObjectKind::View
                    } else {
                        ObjectKind::Table
                    },
                    row_estimate: read(row, 2)?,
                })
            })
            .collect()
    }

    pub async fn list_columns(&mut self, schema: &str) -> DbResult<Vec<ColumnInfo>> {
        let rows = self
            .client
            .query(
                "SELECT c.relname::text, a.attname::text, format_type(a.atttypid, a.atttypmod), NOT a.attnotnull, \
                   EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid AND i.indisprimary AND a.attnum = ANY (i.indkey)) \
                 FROM pg_attribute a \
                 JOIN pg_class c ON c.oid = a.attrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND a.attnum > 0 AND NOT a.attisdropped AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
                 ORDER BY c.relname, a.attnum",
                &[&schema],
            )
            .await
            .map_err(|e| to_error(e, None))?;

        rows.iter()
            .map(|row| {
                Ok(ColumnInfo {
                    table: read(row, 0)?,
                    name: read(row, 1)?,
                    type_name: read(row, 2)?,
                    nullable: read(row, 3)?,
                    primary_key: read(row, 4)?,
                })
            })
            .collect()
    }

    /// Reads the catalog in a transaction of its own. In it the server writes
    /// the schema of every name, and gives up on a lock after 5 seconds. What
    /// the session had set is back afterwards.
    async fn reading_catalog<T>(&mut self, work: impl AsyncFnOnce(&Client) -> DbResult<T>) -> DbResult<T> {
        // Values in definitions are written in the style of the session, so that
        // another session could read another date.
        //
        // `BEGIN` would join an open transaction, and `ROLLBACK` would end it.
        if self.in_transaction {
            return Err(DbError::new(OPEN_TRANSACTION));
        }

        let begun = self
            .simple(
                "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL lock_timeout = '5s'; SET LOCAL search_path TO ''; \
                 SET LOCAL datestyle = 'ISO, YMD'; SET LOCAL intervalstyle = 'postgres'; SET LOCAL extra_float_digits = 1",
            )
            .await;
        let outcome = match begun {
            Ok(()) => work(&self.client).await,
            Err(error) => Err(error),
        };

        if self.client.is_closed() || outcome.as_ref().is_err_and(|e| e.lost) {
            return outcome.map_err(|error| DbError { lost: true, ..error });
        }

        self.simple("ROLLBACK")
            .await
            .map_err(|error| DbError::lost(error.message))?;
        outcome
    }

    pub async fn table_detail(&mut self, schema: &str, table: &str) -> DbResult<TableDetail> {
        // The server adds rows of its own for each partition of the table that
        // a key refers to. Version 11 names their parent.
        let own_keys = if self.version >= 11 {
            "AND NOT EXISTS (SELECT 1 FROM pg_constraint p WHERE p.oid = k.conparentid AND p.conrelid = k.conrelid)"
        } else {
            ""
        };

        let period = if self.version >= 18 { "k.conperiod" } else { "false" };

        self.reading_catalog(async |client| {
            let failed = |e| to_error(e, None);
            let found = client
                .query_opt(
                    "SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r', 'p', 'v', 'm', 'f')",
                    &[&schema, &table],
                )
                .await
                .map_err(failed)?;
            let Some(found) = found else {
                return Err(DbError::new(TABLE_GONE));
            };
            let id: u32 = read(&found, 0)?;

            // `indoption` has the key columns only, `indkey` also the included
            // ones. Both count from 0.
            let indexes = client
                .query(
                    "SELECT i.relname::text, x.indisunique, x.indisprimary, am.amname::text, x.indisvalid, \
                       pg_get_expr(x.indpred, x.indrelid), \
                       COALESCE(array_length(x.indoption::int2[], 1), 0), \
                       ARRAY(SELECT COALESCE(a.attname::text, pg_get_indexdef(x.indexrelid, k, true), '') \
                               || CASE WHEN am.amname = 'btree' AND x.indoption[k - 1] & 1 = 1 THEN ' DESC' ELSE '' END \
                             FROM generate_series(1, x.indnatts::int) k \
                             LEFT JOIN pg_attribute a ON a.attrelid = x.indrelid AND a.attnum = x.indkey[k - 1] AND a.attnum <> 0 \
                             ORDER BY k) \
                     FROM pg_index x \
                     JOIN pg_class i ON i.oid = x.indexrelid \
                     JOIN pg_am am ON am.oid = i.relam \
                     WHERE x.indrelid = $1",
                    &[&id],
                )
                .await
                .map_err(failed)?;
            let foreign_keys = client
                .query(
                    &format!(
                        "SELECT k.conname::text, n.nspname::text, r.relname::text, k.confdeltype::text, k.confupdtype::text, \
                           ARRAY(SELECT a.attname::text FROM unnest(k.conkey) WITH ORDINALITY u(attnum, place) \
                                 JOIN pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.attnum ORDER BY u.place), \
                           ARRAY(SELECT a.attname::text FROM unnest(k.confkey) WITH ORDINALITY u(attnum, place) \
                                 JOIN pg_attribute a ON a.attrelid = k.confrelid AND a.attnum = u.attnum ORDER BY u.place), \
                           {period} \
                         FROM pg_constraint k \
                         JOIN pg_class r ON r.oid = k.confrelid \
                         JOIN pg_namespace n ON n.oid = r.relnamespace \
                         WHERE k.conrelid = $1 AND k.contype = 'f' {own_keys}"
                    ),
                    &[&id],
                )
                .await
                .map_err(failed)?;

            Ok(TableDetail {
                indexes: indexes.iter().map(index_info).collect::<DbResult<_>>()?,
                foreign_keys: foreign_keys.iter().map(foreign_key).collect::<DbResult<_>>()?,
            })
        })
        .await
    }

    pub async fn list_routines(&mut self, schema: &str) -> DbResult<Vec<Routine>> {
        // Older servers tell aggregates apart in another way.
        if self.version < 11 {
            return Ok(Vec::new());
        }

        let rows = self
            .client
            .query(
                "SELECT p.oid, p.proname::text, pg_get_function_identity_arguments(p.oid), p.prokind::text \
                 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                 WHERE n.nspname = $1 AND p.prokind <> 'a' \
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d \
                     WHERE d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')",
                &[&schema],
            )
            .await
            .map_err(|e| to_error(e, None))?;

        rows.iter()
            .map(|row| {
                let kind: String = read(row, 3)?;
                Ok(Routine {
                    name: read(row, 1)?,
                    arguments: read::<Option<String>>(row, 2)?.unwrap_or_default(),
                    kind: if kind == "p" {
                        RoutineKind::Procedure
                    } else {
                        RoutineKind::Function
                    },
                    id: Some(read(row, 0)?),
                })
            })
            .collect()
    }

    pub async fn create_script(&mut self, schema: &str, object: &ScriptOf) -> DbResult<String> {
        if self.version < 12 {
            return Err(DbError::new("CREATE scripts need PostgreSQL 12 or newer."));
        }

        let version = self.version;

        self.reading_catalog(async |client| match object {
            ScriptOf::Table(name) => table_script(client, version, schema, name).await,
            ScriptOf::View(name) => view_script(client, schema, name).await,
            ScriptOf::Routine(routine) => {
                let id = routine.id.unwrap_or_default();
                let row = client
                    .query_one("SELECT pg_get_functiondef($1)", &[&id])
                    .await
                    .map_err(|e| to_error(e, None))?;
                let definition: Option<String> = read(&row, 0)?;
                let definition = definition.ok_or_else(|| DbError::new(OBJECT_GONE))?;
                let missing = things(
                    client,
                    "SELECT 'permissions' FROM pg_proc WHERE oid = $1 AND proacl IS NOT NULL \
                     UNION ALL SELECT 'the comment' FROM pg_description WHERE objoid = $1 AND classoid = 'pg_catalog.pg_proc'::regclass",
                    id,
                )
                .await?;
                Ok(format!("{}{};\n", left_out(&missing), definition.trim_end()))
            }
        })
        .await
    }

    pub async fn apply(&mut self, statements: &[ParamStatement], cancel: &CancellationToken) -> DbResult<Vec<u64>> {
        // Inside the user's transaction, a savepoint undoes just this set.
        let own_transaction = !self.in_transaction;
        let (open, undo) = if own_transaction {
            ("BEGIN", "ROLLBACK")
        } else {
            (
                "SAVEPOINT jbdb_apply",
                "ROLLBACK TO SAVEPOINT jbdb_apply; RELEASE SAVEPOINT jbdb_apply",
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

        if outcome.as_ref().is_err_and(|e| !e.lost)
            && let Err(error) = settle(self.simple(undo), cancel).await
        {
            return Err(not_undone(EDITS_NOT_UNDONE, &error, &outcome));
        }

        outcome
    }

    async fn apply_all(&mut self, statements: &[ParamStatement], cancel: &CancellationToken) -> DbResult<Vec<u64>> {
        let mut counts = Vec::with_capacity(statements.len());

        for (index, statement) in statements.iter().enumerate() {
            let params: Vec<&(dyn ToSql + Sync)> = statement.params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
            let text = &statement.sql;
            // In two steps, because a cancel that comes between them stops nothing on the server.
            let prepared = self.answer(self.client.prepare(text), text, cancel).await?;
            let count = self
                .answer(self.client.execute(&prepared, &params), text, cancel)
                .await?;
            check_one_row(index, statement, count)?;
            counts.push(count);
        }

        Ok(counts)
    }

    pub async fn fetch_value(&mut self, statement: &ParamStatement) -> DbResult<Option<String>> {
        let params: Vec<&(dyn ToSql + Sync)> = statement.params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
        let row = self
            .client
            .query_opt(statement.sql.as_str(), &params)
            .await
            .map_err(|e| to_error(e, Some(&statement.sql)))?;
        row.map_or(Ok(None), |row| read(&row, 0))
    }

    async fn strings(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> DbResult<Vec<String>> {
        let rows = self.client.query(sql, params).await.map_err(|e| to_error(e, None))?;
        rows.iter().map(|row| read(row, 0)).collect()
    }
}

/// Reads the list of what a script lacks.
async fn things(client: &Client, sql: &str, id: u32) -> DbResult<Vec<String>> {
    let rows = client.query(sql, &[&id]).await.map_err(|e| to_error(e, None))?;
    rows.iter().map(|row| read(row, 0)).collect()
}

/// The options of a table or index as they are written in SQL.
const OPTIONS: &str = "(SELECT string_agg(prefix || quote_ident(split_part(o, '=', 1)) || '=' || quote_literal(substr(o, strpos(o, '=') + 1)), ', ') \
     FROM unnest(options) o)";

fn options_of(row: &str, prefix: &str) -> String {
    OPTIONS
        .replace("prefix", &format!("'{prefix}'"))
        .replace("unnest(options)", &format!("unnest({row}.reloptions)"))
}

async fn table_script(client: &Client, version: u32, schema: &str, name: &str) -> DbResult<String> {
    let failed = |e| to_error(e, None);
    let rows = async |sql: &str, id: u32| -> DbResult<Vec<CatalogRow>> {
        let rows = client.query(sql, &[&id]).await.map_err(failed)?;
        rows.iter()
            .map(|row| CatalogRow::from_json(&read::<String>(row, 0)?))
            .collect()
    };

    let table = client
        .query_opt(
            &format!(
                "SELECT c.oid, (to_jsonb(c) || jsonb_build_object( \
                   'x_access', (SELECT amname FROM pg_am WHERE oid = c.relam), \
                   'x_space', (SELECT spcname FROM pg_tablespace WHERE oid = c.reltablespace), \
                   'x_owner', CASE WHEN pg_get_userbyid(c.relowner) <> current_user THEN pg_get_userbyid(c.relowner) END, \
                   'x_partition_key', CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) END, \
                   'x_bound', pg_get_expr(c.relpartbound, c.oid), \
                   'x_options', {}, \
                   'x_toast_options', (SELECT {} FROM pg_class t WHERE t.oid = c.reltoastrelid), \
                   'x_comment', quote_literal(obj_description(c.oid, 'pg_class'))))::text \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r', 'p', 'f')",
                options_of("c", ""),
                options_of("t", "toast.")
            ),
            &[&schema, &name],
        )
        .await
        .map_err(failed)?;
    let Some(table) = table else {
        return Err(DbError::new(OBJECT_GONE));
    };
    let id: u32 = read(&table, 0)?;
    let table = CatalogRow::from_json(&read::<String>(&table, 1)?)?;

    let parents = things(
        client,
        "SELECT quote_ident(n.nspname) || '.' || quote_ident(p.relname) FROM pg_inherits i \
         JOIN pg_class p ON p.oid = i.inhparent JOIN pg_namespace n ON n.oid = p.relnamespace \
         WHERE i.inhrelid = $1 ORDER BY i.inhseqno",
        id,
    )
    .await?;
    let parent_columns = things(
        client,
        "SELECT p.attname::text FROM pg_inherits i \
         JOIN pg_attribute p ON p.attrelid = i.inhparent AND p.attnum > 0 AND NOT p.attisdropped \
         WHERE i.inhrelid = $1 GROUP BY p.attname ORDER BY min(ARRAY[i.inhseqno::int, p.attnum::int])",
        id,
    )
    .await?;
    // One with NO INHERIT is not for the children.
    let inherited_not_null = if version >= 18 {
        "AND EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conrelid = p.attrelid AND k.contype = 'n' \
           AND k.conkey[1] = p.attnum AND NOT k.connoinherit)"
    } else {
        ""
    };
    let not_null = if version >= 18 {
        "|| COALESCE((SELECT jsonb_build_object('x_not_null_name', k.conname, 'x_not_null_no_inherit', k.connoinherit, \
             'x_not_null_not_valid', NOT k.convalidated, 'x_not_null_local', k.conislocal, \
             'x_not_null_comment', quote_literal(obj_description(k.oid, 'pg_constraint')), \
             'x_parent_not_null_name', (SELECT pk.conname FROM pg_inherits i \
               JOIN pg_attribute p ON p.attrelid = i.inhparent AND p.attname = a.attname AND NOT p.attisdropped \
               JOIN pg_constraint pk ON pk.conrelid = p.attrelid AND pk.contype = 'n' AND pk.conkey[1] = p.attnum \
                 AND NOT pk.connoinherit \
               WHERE i.inhrelid = a.attrelid ORDER BY i.inhseqno LIMIT 1)) \
           FROM pg_constraint k WHERE k.conrelid = a.attrelid AND k.contype = 'n' AND k.conkey[1] = a.attnum), '{}')"
    } else {
        ""
    };
    let columns = rows(
        &format!(
            "SELECT (to_jsonb(a) || jsonb_build_object( \
               'x_type', format_type(a.atttypid, a.atttypmod), 'x_storage', t.typstorage, \
               'x_default', pg_get_expr(d.adbin, d.adrelid), \
               'x_collation', (SELECT quote_ident(n.nspname) || '.' || quote_ident(l.collname) \
                 FROM pg_collation l JOIN pg_namespace n ON n.oid = l.collnamespace \
                 WHERE l.oid = a.attcollation AND a.attcollation <> t.typcollation), \
               'x_comment', quote_literal(col_description(a.attrelid, a.attnum)), \
               'x_parent_default', (SELECT pg_get_expr(pd.adbin, pd.adrelid) FROM pg_inherits i \
                 JOIN pg_attribute p ON p.attrelid = i.inhparent AND p.attname = a.attname AND NOT p.attisdropped \
                 JOIN pg_attrdef pd ON pd.adrelid = p.attrelid AND pd.adnum = p.attnum \
                 WHERE i.inhrelid = a.attrelid ORDER BY i.inhseqno LIMIT 1), \
               'x_parent_defaults', (SELECT count(DISTINCT pg_get_expr(pd.adbin, pd.adrelid)) FROM pg_inherits i \
                 JOIN pg_attribute p ON p.attrelid = i.inhparent AND p.attname = a.attname AND NOT p.attisdropped \
                 JOIN pg_attrdef pd ON pd.adrelid = p.attrelid AND pd.adnum = p.attnum \
                 WHERE i.inhrelid = a.attrelid), \
               'x_parent_identity', EXISTS (SELECT 1 FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid AND c.relispartition \
                 JOIN pg_attribute p ON p.attrelid = i.inhparent AND p.attname = a.attname AND p.attidentity <> '' AND NOT p.attisdropped \
                 WHERE i.inhrelid = a.attrelid), \
               'x_parent_not_null', EXISTS (SELECT 1 FROM pg_inherits i \
                 JOIN pg_attribute p ON p.attrelid = i.inhparent AND p.attname = a.attname AND p.attnotnull AND NOT p.attisdropped \
                 {inherited_not_null} WHERE i.inhrelid = a.attrelid)) {not_null})::text \
             FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        ),
        id,
    )
    .await?;
    let sequences = rows(
        "SELECT (to_jsonb(s) || jsonb_build_object('x_type', format_type(s.seqtypid, NULL), 'x_column', a.attname, \
           'x_kind', d.deptype, 'x_schema', n.nspname, 'x_name', c.relname, 'x_persistence', c.relpersistence, \
           'x_column_type', format_type(a.atttypid, NULL), 'x_acl', c.relacl, 'x_comment', quote_literal(obj_description(c.oid, 'pg_class'))))::text \
         FROM pg_depend d JOIN pg_class c ON c.oid = d.objid AND c.relkind = 'S' JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_sequence s ON s.seqrelid = c.oid \
         JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid \
         WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.refclassid = 'pg_catalog.pg_class'::regclass \
           AND d.refobjid = $1 AND d.deptype IN ('a', 'i') ORDER BY c.relname",
        id,
    )
    .await?;
    let index_state = format!(
        "'x_options', {}, 'x_space', (SELECT spcname FROM pg_tablespace WHERE oid = i.reltablespace), \
         'x_invalid', NOT x.indisvalid, 'x_clustered', x.indisclustered",
        options_of("i", "")
    );
    // Those that a partition gets from its parent are written too. The parent
    // takes them over when the partition is attached. It makes foreign keys
    // itself, unless the partition had one of another name. Those with a parent
    // on the same table are the server's own.
    let parent_key =
        "FROM pg_constraint p WHERE p.oid = k.conparentid AND p.conrelid <> k.conrelid AND p.confrelid = k.confrelid";
    let constraints = rows(
        &format!(
            "SELECT jsonb_build_object('x_name', k.conname, 'x_kind', k.contype, 'x_text', pg_get_constraintdef(k.oid), \
               'x_comment', quote_literal(obj_description(k.oid, 'pg_constraint')), 'x_local', k.conislocal, \
               'x_from_parent', k.contype = 'f' AND EXISTS (SELECT 1 {parent_key} AND p.conname = k.conname), \
               'x_other_validity', k.contype = 'f' AND EXISTS (SELECT 1 {parent_key} AND p.convalidated <> k.convalidated), \
               'x_index_comment', quote_literal(obj_description(i.oid, 'pg_class')), {index_state})::text \
             FROM pg_constraint k LEFT JOIN pg_index x ON x.indexrelid = k.conindid AND k.contype IN ('p', 'u', 'x') \
             LEFT JOIN pg_class i ON i.oid = x.indexrelid \
             WHERE k.conrelid = $1 AND k.contype NOT IN ('n', 't') \
               AND (k.contype <> 'f' OR k.conparentid = 0 OR EXISTS (SELECT 1 {parent_key})) \
             ORDER BY array_position('{{p,u,x,c,f}}'::text[], k.contype::text), k.conname"
        ),
        id,
    )
    .await?;
    let indexes = rows(
        &format!(
            "SELECT jsonb_build_object('x_name', i.relname, 'x_text', pg_get_indexdef(i.oid), \
               'x_comment', quote_literal(obj_description(i.oid, 'pg_class')), {index_state})::jsonb::text \
             FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid \
             WHERE x.indrelid = $1 AND NOT EXISTS (SELECT 1 FROM pg_constraint k \
               WHERE k.conindid = x.indexrelid AND k.conrelid = x.indrelid AND k.contype IN ('p', 'u', 'x')) \
             ORDER BY i.relname"
        ),
        id,
    )
    .await?;
    let missing = things(
        client,
        "SELECT thing FROM ( \
           SELECT 1 AS place, 'trigger ' || tgname AS thing FROM pg_trigger t WHERE tgrelid = $1 AND NOT tgisinternal \
             AND COALESCE(to_jsonb(t)->>'tgparentid', '0') = '0' \
           UNION ALL SELECT 2, 'rule ' || rulename FROM pg_rewrite WHERE ev_class = $1 \
           UNION ALL SELECT 3, 'policy ' || polname FROM pg_policy WHERE polrelid = $1 \
           UNION ALL SELECT 4, 'statistics ' || stxname FROM pg_statistic_ext WHERE stxrelid = $1 \
           UNION ALL SELECT DISTINCT 5, 'partitions of this table' FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid \
             WHERE i.inhparent = $1 AND c.relispartition \
           UNION ALL SELECT 6, 'publication ' || p.pubname FROM pg_publication_rel r JOIN pg_publication p ON p.oid = r.prpubid \
             WHERE r.prrelid = $1 \
           UNION ALL SELECT DISTINCT 7, CASE WHEN tgisinternal AND tgconstraint <> 0 THEN 'the disabled state of constraint checks' \
               ELSE 'the state of trigger ' || tgname END \
             FROM pg_trigger t WHERE tgrelid = $1 AND tgenabled <> 'O' \
             AND (tgisinternal OR COALESCE(to_jsonb(t)->>'tgparentid', '0') <> '0') \
           UNION ALL SELECT DISTINCT 8, 'the statistics target of index ' || i.relname FROM pg_index x \
             JOIN pg_class i ON i.oid = x.indexrelid JOIN pg_attribute a ON a.attrelid = i.oid \
             WHERE x.indrelid = $1 AND a.attstattarget <> -1 \
         ) x ORDER BY place, thing",
        id,
    )
    .await?;

    script::postgres(PostgresTable {
        version,
        schema: schema.to_owned(),
        name: name.to_owned(),
        table,
        parents,
        parent_columns,
        columns,
        sequences,
        constraints,
        indexes,
        missing,
    })
}

async fn view_script(client: &Client, schema: &str, name: &str) -> DbResult<String> {
    let failed = |e| to_error(e, None);
    let row = client
        .query_opt(
            "SELECT c.oid, c.relkind = 'm', c.relispopulated, pg_get_viewdef(c.oid), \
               ARRAY(SELECT quote_ident(split_part(o, '=', 1)) || '=' || quote_literal(substr(o, strpos(o, '=') + 1)) \
                     FROM unnest(c.reloptions) o) \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('v', 'm')",
            &[&schema, &name],
        )
        .await
        .map_err(failed)?;
    let Some(row) = row else {
        return Err(DbError::new(OBJECT_GONE));
    };
    let id: u32 = read(&row, 0)?;
    let stored: bool = read(&row, 1)?;
    let filled: bool = read(&row, 2)?;
    let query: Option<String> = read(&row, 3)?;
    let query = query.ok_or_else(|| DbError::new(OBJECT_GONE))?;
    let query = query.trim_end().trim_end_matches(';');
    let options: Vec<String> = read(&row, 4)?;

    let engine = Engine::Postgres;
    let name = format!("{}.{}", engine.quote_ident(schema), engine.quote_ident(name));
    let options = match options.as_slice() {
        [] => String::new(),
        options => format!(" WITH ({})", options.join(", ")),
    };

    let missing = things(
        client,
        "SELECT thing FROM ( \
           SELECT 1 AS place, 'trigger ' || tgname AS thing FROM pg_trigger WHERE tgrelid = $1 AND NOT tgisinternal \
           UNION ALL SELECT 2, 'rule ' || rulename FROM pg_rewrite WHERE ev_class = $1 AND rulename <> '_RETURN' \
           UNION ALL SELECT DISTINCT 3, 'column defaults' FROM pg_attrdef WHERE adrelid = $1 \
           UNION ALL SELECT DISTINCT 4, 'comments' FROM pg_description WHERE objoid = $1 AND classoid = 'pg_catalog.pg_class'::regclass \
           UNION ALL SELECT 5, 'permissions' FROM pg_class WHERE oid = $1 AND (relacl IS NOT NULL \
             OR EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = $1 AND attacl IS NOT NULL)) \
           UNION ALL SELECT 6, 'TOAST options' FROM pg_class c JOIN pg_class t ON t.oid = c.reltoastrelid \
             WHERE c.oid = $1 AND t.reloptions IS NOT NULL \
           UNION ALL SELECT 7, 'tablespace ' || s.spcname FROM pg_class c JOIN pg_tablespace s ON s.oid = c.reltablespace WHERE c.oid = $1 \
         ) x ORDER BY place, thing",
        id,
    )
    .await?;
    let notes = left_out(&missing);

    if !stored {
        return Ok(format!("{notes}CREATE OR REPLACE VIEW {name}{options} AS\n{query};\n"));
    }

    let data = if filled { "" } else { "\nWITH NO DATA" };
    let mut script = format!("{notes}CREATE MATERIALIZED VIEW {name}{options} AS\n{query}{data};\n");
    let indexes = client
        .query(
            "SELECT pg_get_indexdef(x.indexrelid) FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid \
             WHERE x.indrelid = $1 ORDER BY i.relname",
            &[&id],
        )
        .await
        .map_err(failed)?;

    for index in &indexes {
        let index: String = read(index, 0)?;
        script.push_str(&format!("\n{index};\n"));
    }

    Ok(script)
}

/// 17 for "17.2 (Debian 17.2-1)", 9 for "9.6.24".
fn major_version(version: &str) -> u32 {
    let end = version.find(|c: char| !c.is_ascii_digit()).unwrap_or(version.len());
    version[..end].parse().unwrap_or(0)
}

fn index_info(row: &Row) -> DbResult<IndexInfo> {
    let method: String = read(row, 3)?;
    let keys: i32 = read(row, 6)?;
    let mut columns: Vec<String> = read(row, 7)?;
    let included = columns.split_off(columns.len().min(keys.max(0) as usize));
    let valid: bool = read(row, 4)?;

    Ok(IndexInfo {
        name: read(row, 0)?,
        columns,
        included,
        unique: read(row, 1)?,
        primary_key: read(row, 2)?,
        method: (method != "btree").then_some(method),
        filter: read(row, 5)?,
        unused: (!valid).then_some("invalid"),
    })
}

fn foreign_key(row: &Row) -> DbResult<ForeignKey> {
    let rule = |column| {
        let rule: String = read(row, column)?;
        let words = match rule.as_str() {
            "r" => "restrict",
            "c" => "cascade",
            "n" => "set null",
            "d" => "set default",
            _ => return Ok(None),
        };
        Ok(Some(words.to_owned()))
    };

    Ok(ForeignKey {
        name: read(row, 0)?,
        columns: read(row, 5)?,
        ref_schema: read(row, 1)?,
        ref_table: read(row, 2)?,
        ref_columns: read(row, 6)?,
        on_delete: rule(3)?,
        on_update: rule(4)?,
        period: read(row, 7)?,
    })
}

/// `Row::get` panics on text that is not UTF-8, and a panic ends the app.
fn read<'a, T: FromSql<'a>>(row: &'a Row, column: usize) -> DbResult<T> {
    row.try_get(column).map_err(|_| not_utf8(row.columns()[column].name()))
}

/// The text of a `json` value. The driver has no `&str` for it.
struct JsonText<'a>(&'a str);

impl<'a> FromSql<'a> for JsonText<'a> {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(std::str::from_utf8(raw)?))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::JSON
    }
}

/// The server sends such text after `SET client_encoding`, or from a database
/// whose encoding is `SQL_ASCII`.
fn not_utf8(column: &str) -> DbError {
    DbError::new(format!(
        "Column \"{column}\" has text that is not UTF-8, so DBFinch cannot show it. \
         If client_encoding was changed, run SET client_encoding TO 'UTF8'."
    ))
}

fn reads_only(statement: &str) -> bool {
    guard::check_read_only(Engine::Postgres, statement).is_ok()
}

fn tls_connector(request: &ConnectRequest) -> DbResult<native_tls::TlsConnector> {
    let tls = &request.connection.tls;
    let mut builder = native_tls::TlsConnector::builder();

    if tls.trust_server_cert {
        builder.danger_accept_invalid_certs(true);
        builder.danger_accept_invalid_hostnames(true);
    }

    for certificate in extra_roots(request)? {
        builder.add_root_certificate(certificate);
    }

    builder
        .build()
        .map_err(|e| DbError::new(format!("TLS setup failed: {e}")))
}

/// Native TLS that checks the certificate against `cert_hostname` when the
/// connection names one (a tunnel reached through 127.0.0.1).
#[derive(Clone)]
struct Tls {
    connector: native_tls::TlsConnector,
    domain: Option<String>,
}

impl<S> MakeTlsConnect<S> for Tls
where
    S: AsyncRead + AsyncWrite + Unpin + 'static + Send,
{
    type Stream = postgres_native_tls::TlsStream<S>;
    type TlsConnect = postgres_native_tls::TlsConnector;
    type Error = native_tls::Error;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Self::Error> {
        let domain = self.domain.as_deref().unwrap_or(domain);
        Ok(postgres_native_tls::TlsConnector::new(self.connector.clone(), domain))
    }
}

/// Root certificates from the connection's CA file (all blocks of a bundle).
pub(crate) fn extra_roots(request: &ConnectRequest) -> DbResult<Vec<native_tls::Certificate>> {
    let Some(path) = &request.ca_path else {
        return Ok(Vec::new());
    };

    let text = std::fs::read_to_string(path)
        .map_err(|e| DbError::new(format!("Cannot read CA file {}: {e}", path.display())))?;
    let mut certificates = Vec::new();

    for block in text.split("-----END CERTIFICATE-----") {
        let Some(start) = block.find("-----BEGIN CERTIFICATE-----") else {
            continue;
        };
        let pem = format!("{}-----END CERTIFICATE-----\n", &block[start..]);
        let certificate = native_tls::Certificate::from_pem(pem.as_bytes())
            .map_err(|e| DbError::new(format!("Bad certificate in {}: {e}", path.display())))?;
        certificates.push(certificate);
    }

    if certificates.is_empty() {
        return Err(DbError::new(format!("No certificates found in {}", path.display())));
    }

    Ok(certificates)
}

fn column_meta(name: &str, ty: &Type) -> ColumnMeta {
    let kind = match *ty {
        Type::INT2
        | Type::INT4
        | Type::INT8
        | Type::FLOAT4
        | Type::FLOAT8
        | Type::NUMERIC
        | Type::OID
        | Type::MONEY => ColKind::Number,
        Type::BOOL => ColKind::Bool,
        Type::DATE | Type::TIME | Type::TIMETZ | Type::TIMESTAMP | Type::TIMESTAMPTZ | Type::INTERVAL => {
            ColKind::DateTime
        }
        Type::BYTEA => ColKind::Binary,
        Type::JSON | Type::JSONB => ColKind::Json,
        _ => ColKind::Text,
    };

    ColumnMeta {
        name: name.to_owned(),
        type_name: ty.name().to_owned(),
        kind,
    }
}

/// Text of a value for a file, uncut. Needs `bytea_output = 'hex'`.
fn full_text(value: &str, kind: ColKind) -> Cell<'_> {
    match (kind, value.strip_prefix("\\x")) {
        (ColKind::Bool, _) => Cell::Text(cell_text(value, kind)),
        (ColKind::Binary, Some(hex)) => Cell::Hex(hex),
        _ => value.into(),
    }
}

/// Display text for a value in PostgreSQL's text format.
pub fn cell_text(value: &str, kind: ColKind) -> Cow<'_, str> {
    match kind {
        ColKind::Bool => match value {
            "t" => Cow::Borrowed("true"),
            "f" => Cow::Borrowed("false"),
            other => Cow::Borrowed(other),
        },
        ColKind::Binary => match value.strip_prefix("\\x") {
            Some(hex) => Cow::Owned(hex_preview(hex)),
            None => cut_long(value),
        },
        _ => cut_long(value),
    }
}

pub(crate) fn to_error(error: tokio_postgres::Error, text: Option<&str>) -> DbError {
    if let Some(db) = error.as_db_error() {
        let mut message = format!("{}: {}", db.severity(), db.message());

        if let Some(detail) = db.detail() {
            message.push_str(&format!("\nDETAIL: {detail}"));
        }

        if let Some(hint) = db.hint() {
            message.push_str(&format!("\nHINT: {hint}"));
        }

        message.push_str(&format!("\nSQLSTATE: {}", db.code().code()));

        let line = match (db.position(), text) {
            (Some(tokio_postgres::error::ErrorPosition::Original(position)), Some(text)) => {
                let byte = sqltext::char_to_byte(text, (*position as usize).saturating_sub(1));
                Some(sqltext::line_of(text, byte))
            }
            _ => None,
        };

        return DbError {
            message,
            line,
            lost: false,
            unreachable: false,
        };
    }

    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);

    while let Some(inner) = source {
        let text = inner.to_string();

        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }

        source = inner.source();
    }

    // Resets and broken pipes come as I/O errors, not as "closed".
    let io = std::error::Error::source(&error).is_some_and(|source| source.is::<std::io::Error>());

    DbError {
        message,
        line: None,
        lost: error.is_closed() || io,
        unreachable: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_major_version() {
        assert_eq!(major_version("17.2 (Debian 17.2-1.pgdg120+1)"), 17);
        assert_eq!(major_version("9.6.24"), 9);
        assert_eq!(major_version("18beta1"), 18);
        assert_eq!(major_version(""), 0);
        assert_eq!(major_version("unknown"), 0);
    }

    #[test]
    fn formats_text_values() {
        assert_eq!(cell_text("t", ColKind::Bool), "true");
        assert_eq!(cell_text("\\xdeadbeef", ColKind::Binary), "0xDEADBEEF");
        assert_eq!(cell_text("12.50", ColKind::Number), "12.50");
        assert_eq!(
            cell_text("2026-01-02 03:04:05+00", ColKind::DateTime),
            "2026-01-02 03:04:05+00"
        );
        assert!(cell_text(&"a".repeat(5000), ColKind::Text).ends_with(crate::result::CUT_MARK));
    }
}
