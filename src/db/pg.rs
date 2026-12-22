//! PostgreSQL through tokio-postgres, TLS through the Windows certificate store.

use std::borrow::Cow;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{AsyncMessage, Client, SimpleQueryMessage};
use tokio_util::sync::CancellationToken;

use super::{
    APPLICATION_NAME, BUDGET_SPENT, Budget, Collector, ColumnInfo, ConnectRequest, DbError, DbObject, DbResult,
    ExecEvent, ExecOptions, ObjectKind, ParamStatement, Sink, TxVerb, check_one_row, is_unreachable_tcp_error,
    mentions_transaction_control, statement_label, transaction_verb,
};
use crate::config::{Engine, TlsMode};
use crate::result::{Capped, ColKind, ColumnMeta, cut_long, hex_preview};
use crate::sqltext;

/// How long to wait for a stopped query's last messages before giving up on
/// the connection.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// SQLSTATE of any command sent to a failed transaction that is still open.
const FAILED_TRANSACTION: &str = "25P02";

pub struct Conn {
    client: Client,
    tls: Box<Tls>,
    notices: mpsc::UnboundedReceiver<String>,
    in_transaction: bool,
}

/// How one statement ended when it did not fail.
enum Ended {
    Complete,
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
        let (client, mut socket) = config.connect(tls.clone()).await.map_err(|e| {
            let unreachable = std::error::Error::source(&e)
                .and_then(|source| source.downcast_ref::<std::io::Error>())
                .is_some_and(|io| is_unreachable_tcp_error(io.kind()));
            DbError {
                unreachable,
                ..to_error(e, None)
            }
        })?;

        let (notice_tx, notices) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut messages = futures_util::stream::poll_fn(move |cx| socket.poll_message(cx));

            while let Some(message) = messages.next().await {
                match message {
                    Ok(AsyncMessage::Notice(notice)) => {
                        let _ = notice_tx.send(format!("{}: {}", notice.severity(), notice.message()));
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        let mut conn = Conn {
            client,
            tls: Box::new(tls),
            notices,
            in_transaction: false,
        };
        let version = conn.scalar("SHOW server_version").await?.unwrap_or_default();
        let short = version.split_whitespace().next().unwrap_or("").to_owned();
        Ok((conn, format!("PostgreSQL {short}")))
    }

    pub fn in_transaction(&self) -> bool {
        self.in_transaction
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
                return Ok(row.get(0).map(str::to_owned));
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
            let stopped = !matches!(ended, Ok(Ended::Complete));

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
        // Prepare first: it gives the column types without running anything.
        let prepared = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DbError::cancelled()),
            prepared = self.client.prepare(text) => prepared.map_err(|e| to_error(e, Some(text)))?,
        };

        let types: Vec<Type> = prepared.columns().iter().map(|c| c.type_().clone()).collect();
        drop(prepared);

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

                    let cells = (0..row.len()).map(|i| {
                        row.get(i)
                            .map(|v| cell_text(v, column_kinds.get(i).copied().unwrap_or(ColKind::Text)))
                    });

                    if let Some(reason) = active.push(sink, cells) {
                        capped = Some(reason);
                        break;
                    }
                }
                Some(Ok(SimpleQueryMessage::CommandComplete(count))) => match collector.take() {
                    Some(done) => budget.finish(done, sink, None),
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

        if capped.is_some() || interrupted {
            // Stop the server-side query now, then read what is left so the
            // cancel cannot reach a later statement.
            let _ = tokio::time::timeout(
                DRAIN_TIMEOUT,
                self.client.cancel_token().cancel_query(Tls::clone(&self.tls)),
            )
            .await;
            let drain = async {
                while let Some(message) = stream.next().await {
                    if let Err(error) = message {
                        let error = to_error(error, Some(text));
                        if error.lost {
                            return Err(error);
                        }

                        break;
                    }
                }

                Ok(())
            };

            match tokio::time::timeout(DRAIN_TIMEOUT, drain).await {
                Ok(drained) => drained?,
                Err(_) => {
                    return Err(DbError::lost(
                        "The query did not stop in time, so the connection was closed. Run again to reconnect.",
                    ));
                }
            }
        }

        if interrupted {
            return Err(DbError::cancelled());
        }

        match (failure, capped) {
            (Some(error), _) => Err(error),
            (None, Some(capped)) => Ok(Ended::Stopped(capped)),
            (None, None) => Ok(Ended::Complete),
        }
    }

    fn forward_notices(&mut self, sink: &mut Sink<'_>) {
        while let Ok(notice) = self.notices.try_recv() {
            sink(ExecEvent::Message(notice));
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

        Ok(rows
            .iter()
            .map(|row| {
                let kind: String = row.get(1);
                DbObject {
                    name: row.get(0),
                    kind: if kind == "v" || kind == "m" {
                        ObjectKind::View
                    } else {
                        ObjectKind::Table
                    },
                    row_estimate: row.get(2),
                }
            })
            .collect())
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

        Ok(rows
            .iter()
            .map(|row| ColumnInfo {
                table: row.get(0),
                name: row.get(1),
                type_name: row.get(2),
                nullable: row.get(3),
                primary_key: row.get(4),
            })
            .collect())
    }

    pub async fn apply(&mut self, statements: &[ParamStatement]) -> DbResult<Vec<u64>> {
        // Inside the user's transaction, a savepoint undoes just this set.
        let own_transaction = !self.in_transaction;
        let (open, undo, close) = if own_transaction {
            ("BEGIN", "ROLLBACK", "COMMIT")
        } else {
            (
                "SAVEPOINT jbdb_apply",
                "ROLLBACK TO SAVEPOINT jbdb_apply; RELEASE SAVEPOINT jbdb_apply",
                "RELEASE SAVEPOINT jbdb_apply",
            )
        };

        self.simple(open).await?;
        let mut counts = Vec::with_capacity(statements.len());

        for (index, statement) in statements.iter().enumerate() {
            let params: Vec<&(dyn ToSql + Sync)> = statement.params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
            let outcome = match self.client.execute(statement.sql.as_str(), &params).await {
                Ok(count) => check_one_row(index, statement, count).map(|()| count),
                Err(error) => Err(to_error(error, Some(&statement.sql))),
            };

            match outcome {
                Ok(count) => counts.push(count),
                Err(error) => {
                    let _ = self.simple(undo).await;
                    return Err(error);
                }
            }
        }

        self.simple(close).await?;
        Ok(counts)
    }

    pub async fn fetch_value(&mut self, statement: &ParamStatement) -> DbResult<Option<String>> {
        let params: Vec<&(dyn ToSql + Sync)> = statement.params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
        let row = self
            .client
            .query_opt(statement.sql.as_str(), &params)
            .await
            .map_err(|e| to_error(e, Some(&statement.sql)))?;
        Ok(row.and_then(|row| row.get::<_, Option<String>>(0)))
    }

    async fn strings(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> DbResult<Vec<String>> {
        let rows = self.client.query(sql, params).await.map_err(|e| to_error(e, None))?;
        Ok(rows.iter().map(|row| row.get::<_, String>(0)).collect())
    }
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
