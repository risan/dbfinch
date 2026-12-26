//! The worker thread: one tokio runtime that owns every database client.
//! The UI sends `Command`s and reads `Event`s; the worker asks for a repaint
//! after each event, so the UI never polls.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::csv_file::Progress;
use crate::db::{
    ColumnInfo, ConnectRequest, DbClient, DbError, DbObject, DbResult, ExecEvent, ExecOptions, Exported,
    ParamStatement, Routine, ScriptOf, ServerInfo, TableDetail,
};
use crate::guard;
use crate::plan::Plan;

pub type SessionId = u64;

/// Idle time after which a session pings before running, to notice a
/// connection the network dropped (SSM closes idle sessions after ~20 min).
const PING_AFTER_IDLE: Duration = Duration::from_secs(45);
pub const CONNECTION_REPLACED: &str = "The connection was replaced. Its temporary tables and settings are gone.";
/// A ping that takes longer means a half-open connection: reconnect.
const PING_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_EVERY: Duration = Duration::from_secs(3);
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxAction {
    Commit,
    Rollback,
}

#[derive(Clone, Debug)]
pub struct Probe {
    pub key: String,
    pub host: String,
    pub port: u16,
}

pub enum Command {
    Test {
        request_id: u64,
        request: ConnectRequest,
    },
    Open {
        session: SessionId,
        request: ConnectRequest,
    },
    Close {
        session: SessionId,
    },
    Reconnect {
        session: SessionId,
    },
    Execute {
        session: SessionId,
        run_id: u64,
        sql: String,
        options: ExecOptions,
        /// Open a transaction first if none is open (Manual mode).
        manual: bool,
    },
    /// Runs a query that only reads, and saves all its rows as a CSV file.
    Export {
        session: SessionId,
        run_id: u64,
        sql: String,
        target: PathBuf,
        /// Refuse on any other connection than this one.
        connection: Option<u64>,
    },
    /// Asks how the server would run a statement, without running it.
    Explain {
        session: SessionId,
        run_id: u64,
        sql: String,
        /// The setting of now: the session can be older than it.
        read_only: bool,
    },
    Cancel {
        session: SessionId,
    },
    EndTransaction {
        session: SessionId,
        action: TxAction,
    },
    LoadDatabases {
        session: SessionId,
    },
    LoadSchemas {
        session: SessionId,
    },
    LoadObjects {
        session: SessionId,
        schema: String,
    },
    LoadColumns {
        session: SessionId,
        schema: String,
    },
    /// The indexes and foreign keys of a table.
    LoadDetail {
        session: SessionId,
        schema: String,
        table: String,
    },
    LoadRoutines {
        session: SessionId,
        schema: String,
    },
    LoadScript {
        session: SessionId,
        request_id: u64,
        schema: String,
        object: ScriptOf,
    },
    Apply {
        session: SessionId,
        run_id: u64,
        statements: Vec<ParamStatement>,
    },
    FetchValue {
        session: SessionId,
        request_id: u64,
        statement: ParamStatement,
    },
    SetProbes(Vec<Probe>),
}

#[derive(Debug)]
pub enum Event {
    TestResult {
        request_id: u64,
        result: Result<ServerInfo, DbError>,
    },
    Opened {
        session: SessionId,
        result: Result<ServerInfo, DbError>,
    },
    Reconnected {
        session: SessionId,
        result: Result<ServerInfo, DbError>,
        lost_transaction: bool,
    },
    Exec {
        session: SessionId,
        run_id: u64,
        event: ExecEvent,
    },
    RunFinished {
        session: SessionId,
        run_id: u64,
        result: Result<(), DbError>,
        elapsed: Duration,
        in_transaction: bool,
        /// The number of the connection it ran on, once it had one.
        connection: Option<u64>,
    },
    ExportProgress {
        session: SessionId,
        run_id: u64,
        progress: Progress,
    },
    ExportFinished {
        session: SessionId,
        run_id: u64,
        result: Result<Exported, DbError>,
        elapsed: Duration,
        in_transaction: bool,
        /// The server rolled back the transaction that was open.
        transaction_lost: bool,
    },
    Explained {
        session: SessionId,
        run_id: u64,
        result: Result<Plan, DbError>,
        elapsed: Duration,
        in_transaction: bool,
        /// The connection was replaced or closed, so temporary tables and
        /// settings are gone.
        new_connection: bool,
        /// The server rolled back the transaction that was open.
        transaction_lost: bool,
    },
    TransactionEnded {
        session: SessionId,
        action: TxAction,
        result: Result<(), DbError>,
        /// A refused COMMIT can leave the transaction open.
        in_transaction: bool,
    },
    Databases {
        session: SessionId,
        result: Result<Vec<String>, DbError>,
    },
    Schemas {
        session: SessionId,
        result: Result<Vec<String>, DbError>,
    },
    Objects {
        session: SessionId,
        schema: String,
        result: Result<Vec<DbObject>, DbError>,
    },
    Columns {
        session: SessionId,
        schema: String,
        result: Result<Vec<ColumnInfo>, DbError>,
    },
    Detail {
        session: SessionId,
        schema: String,
        table: String,
        result: Result<TableDetail, DbError>,
    },
    Routines {
        session: SessionId,
        schema: String,
        result: Result<Vec<Routine>, DbError>,
    },
    /// The CREATE script of one object.
    Script {
        request_id: u64,
        result: Result<String, DbError>,
    },
    Applied {
        session: SessionId,
        run_id: u64,
        result: Result<Vec<u64>, DbError>,
        in_transaction: bool,
    },
    Value {
        session: SessionId,
        request_id: u64,
        result: Result<Option<String>, DbError>,
    },
    Probe {
        key: String,
        up: bool,
    },
}

pub type Repaint = Arc<dyn Fn() + Send + Sync>;

/// The UI side of the worker.
pub struct WorkerHandle {
    commands: mpsc::UnboundedSender<Command>,
    pub events: std::sync::mpsc::Receiver<Event>,
}

impl WorkerHandle {
    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> (Self, mpsc::UnboundedReceiver<Command>) {
        let (commands, receiver) = mpsc::unbounded_channel();
        let (_, events) = std::sync::mpsc::channel();
        (Self { commands, events }, receiver)
    }
}

#[derive(Clone)]
struct Outbox {
    events: std::sync::mpsc::Sender<Event>,
    repaint: Repaint,
}

impl Outbox {
    fn send(&self, event: Event) {
        let _ = self.events.send(event);
        (self.repaint)();
    }
}

pub fn start(repaint: Repaint) -> WorkerHandle {
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = std::sync::mpsc::channel();
    let outbox = Outbox {
        events: event_tx,
        repaint,
    };

    std::thread::Builder::new()
        .name("db-worker".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            runtime.block_on(run(command_rx, outbox));
        })
        .expect("worker thread");

    WorkerHandle {
        commands: command_tx,
        events: event_rx,
    }
}

struct SessionHandle {
    commands: mpsc::UnboundedSender<SessionCommand>,
    /// The most recently queued run, which the UI shows as running.
    latest_run: Option<CancellationToken>,
    /// Set on Close: commands still queued are dropped, not run.
    closed: CancellationToken,
}

enum SessionCommand {
    Reconnect,
    Execute {
        run_id: u64,
        sql: String,
        options: ExecOptions,
        manual: bool,
        token: CancellationToken,
    },
    Export {
        run_id: u64,
        sql: String,
        target: PathBuf,
        connection: Option<u64>,
        token: CancellationToken,
    },
    Explain {
        run_id: u64,
        sql: String,
        read_only: bool,
        token: CancellationToken,
    },
    EndTransaction(TxAction),
    LoadDatabases,
    LoadSchemas,
    LoadObjects(String),
    LoadColumns(String),
    LoadDetail {
        schema: String,
        table: String,
    },
    LoadRoutines(String),
    LoadScript {
        request_id: u64,
        schema: String,
        object: ScriptOf,
    },
    Apply {
        run_id: u64,
        statements: Vec<ParamStatement>,
        token: CancellationToken,
    },
    FetchValue {
        request_id: u64,
        statement: ParamStatement,
    },
}

async fn run(mut commands: mpsc::UnboundedReceiver<Command>, outbox: Outbox) {
    let mut sessions: HashMap<SessionId, SessionHandle> = HashMap::new();
    let (probes, probe_list) = watch::channel(Vec::new());
    tokio::spawn(probe_loop(probe_list, outbox.clone()));

    while let Some(command) = commands.recv().await {
        let forward = |sessions: &HashMap<SessionId, SessionHandle>, session: SessionId, cmd: SessionCommand| {
            if let Some(handle) = sessions.get(&session) {
                let _ = handle.commands.send(cmd);
            }
        };

        match command {
            Command::Test { request_id, request } => {
                let outbox = outbox.clone();
                tokio::spawn(async move {
                    let result = match DbClient::connect(&request).await {
                        Ok((client, info)) => {
                            client.close().await;
                            Ok(info)
                        }
                        Err(error) => Err(error),
                    };
                    outbox.send(Event::TestResult { request_id, result });
                });
            }
            Command::Open { session, request } => {
                let (tx, rx) = mpsc::unbounded_channel();
                let handle = SessionHandle {
                    commands: tx,
                    latest_run: None,
                    closed: CancellationToken::new(),
                };
                tokio::spawn(session_task(
                    session,
                    request,
                    rx,
                    handle.closed.clone(),
                    outbox.clone(),
                ));
                sessions.insert(session, handle);
            }
            Command::Close { session } => {
                if let Some(handle) = sessions.remove(&session) {
                    handle.closed.cancel();
                }
            }
            Command::Cancel { session } => {
                if let Some(token) = sessions.get(&session).and_then(|handle| handle.latest_run.as_ref()) {
                    token.cancel();
                }
            }
            Command::Reconnect { session } => forward(&sessions, session, SessionCommand::Reconnect),
            Command::Execute {
                session,
                run_id,
                sql,
                options,
                manual,
            } => {
                if let Some(handle) = sessions.get_mut(&session) {
                    let token = handle.closed.child_token();
                    handle.latest_run = Some(token.clone());
                    let _ = handle.commands.send(SessionCommand::Execute {
                        run_id,
                        sql,
                        options,
                        manual,
                        token,
                    });
                }
            }
            Command::Export {
                session,
                run_id,
                sql,
                target,
                connection,
            } => {
                if let Some(handle) = sessions.get_mut(&session) {
                    let token = handle.closed.child_token();
                    handle.latest_run = Some(token.clone());
                    let _ = handle.commands.send(SessionCommand::Export {
                        run_id,
                        sql,
                        target,
                        connection,
                        token,
                    });
                }
            }
            Command::Explain {
                session,
                run_id,
                sql,
                read_only,
            } => {
                if let Some(handle) = sessions.get_mut(&session) {
                    let token = handle.closed.child_token();
                    handle.latest_run = Some(token.clone());
                    let _ = handle.commands.send(SessionCommand::Explain {
                        run_id,
                        sql,
                        read_only,
                        token,
                    });
                }
            }
            Command::EndTransaction { session, action } => {
                forward(&sessions, session, SessionCommand::EndTransaction(action))
            }
            Command::LoadDatabases { session } => forward(&sessions, session, SessionCommand::LoadDatabases),
            Command::LoadSchemas { session } => forward(&sessions, session, SessionCommand::LoadSchemas),
            Command::LoadObjects { session, schema } => {
                forward(&sessions, session, SessionCommand::LoadObjects(schema))
            }
            Command::LoadColumns { session, schema } => {
                forward(&sessions, session, SessionCommand::LoadColumns(schema))
            }
            Command::LoadDetail { session, schema, table } => {
                forward(&sessions, session, SessionCommand::LoadDetail { schema, table })
            }
            Command::LoadRoutines { session, schema } => {
                forward(&sessions, session, SessionCommand::LoadRoutines(schema))
            }
            Command::LoadScript {
                session,
                request_id,
                schema,
                object,
            } => forward(
                &sessions,
                session,
                SessionCommand::LoadScript {
                    request_id,
                    schema,
                    object,
                },
            ),
            Command::Apply {
                session,
                run_id,
                statements,
            } => {
                if let Some(handle) = sessions.get_mut(&session) {
                    let token = handle.closed.child_token();
                    handle.latest_run = Some(token.clone());
                    let _ = handle.commands.send(SessionCommand::Apply {
                        run_id,
                        statements,
                        token,
                    });
                }
            }
            Command::FetchValue {
                session,
                request_id,
                statement,
            } => forward(&sessions, session, SessionCommand::FetchValue { request_id, statement }),
            Command::SetProbes(list) => {
                let _ = probes.send(list);
            }
        }
    }
}

struct Session {
    id: SessionId,
    request: ConnectRequest,
    client: Option<DbClient>,
    last_used: Instant,
    in_transaction: bool,
    /// The connection dropped while a transaction was open; told to the UI
    /// with the next reconnect.
    transaction_lost: bool,
    /// The number of the connection that the last run used.
    run_connection: Option<u64>,
    outbox: Outbox,
}

impl Session {
    /// Makes sure there is a live connection; reconnects once by itself.
    async fn ensure_alive(&mut self) -> Result<(), DbError> {
        let idle = self.last_used.elapsed() > PING_AFTER_IDLE;

        if let Some(client) = self.client.as_mut() {
            if !idle {
                return Ok(());
            }

            if matches!(tokio::time::timeout(PING_TIMEOUT, client.ping()).await, Ok(Ok(()))) {
                return Ok(());
            }
        }

        self.reconnect().await.map(|_| ())
    }

    async fn reconnect(&mut self) -> Result<ServerInfo, DbError> {
        if let Some(old) = self.client.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), old.close()).await;
        }

        let lost_transaction = std::mem::take(&mut self.transaction_lost) || self.in_transaction;
        self.in_transaction = false;
        let result = DbClient::connect(&self.request).await;

        let result = result.map(|(client, info)| {
            self.client = Some(client);
            self.last_used = Instant::now();
            info
        });

        self.outbox.send(Event::Reconnected {
            session: self.id,
            result: result.clone(),
            lost_transaction,
        });
        result
    }

    fn client(&mut self) -> Result<&mut DbClient, DbError> {
        self.client
            .as_mut()
            .ok_or_else(|| DbError::lost("Not connected. Use Reconnect."))
    }

    /// Notes a lost connection so the next command reconnects.
    fn check<T>(&mut self, result: &Result<T, DbError>) {
        self.last_used = Instant::now();

        if let Err(error) = result
            && (error.lost || self.client.as_ref().is_some_and(DbClient::is_closed))
        {
            self.client = None;
            self.transaction_lost |= self.in_transaction;
            self.in_transaction = false;
        }
    }

    /// Runs one operation on a live client and notes a lost connection.
    async fn with_client<T>(&mut self, operation: impl AsyncFnOnce(&mut DbClient) -> DbResult<T>) -> DbResult<T> {
        // Inside a transaction, reconnecting would silently drop it.
        if !self.in_transaction
            && let Err(error) = self.ensure_alive().await
        {
            self.check::<T>(&Err(error.clone()));
            return Err(error);
        }

        let result = match self.client() {
            Ok(client) => operation(client).await,
            Err(error) => Err(error),
        };
        self.check(&result);
        result
    }
}

async fn session_task(
    id: SessionId,
    request: ConnectRequest,
    mut commands: mpsc::UnboundedReceiver<SessionCommand>,
    closed: CancellationToken,
    outbox: Outbox,
) {
    let mut session = Session {
        id,
        request,
        client: None,
        last_used: Instant::now(),
        in_transaction: false,
        transaction_lost: false,
        run_connection: None,
        outbox: outbox.clone(),
    };

    let opened = tokio::select! {
        biased;
        _ = closed.cancelled() => return refuse_waiting(id, commands, &outbox),
        opened = DbClient::connect(&session.request) => opened,
    };
    let result = opened.map(|(client, info)| {
        session.client = Some(client);
        info
    });
    outbox.send(Event::Opened { session: id, result });

    loop {
        let command = tokio::select! {
            biased;
            _ = closed.cancelled() => break,
            command = commands.recv() => command,
        };
        let Some(command) = command else {
            break;
        };
        match command {
            SessionCommand::Reconnect => {
                let _ = session.reconnect().await;
            }
            SessionCommand::Execute {
                run_id,
                sql,
                options,
                manual,
                token,
            } => {
                let started = Instant::now();
                session.run_connection = None;

                let result = run_batch(&mut session, run_id, &sql, &options, manual, &token).await;
                session.check(&result);

                if let Some(client) = session.client.as_mut() {
                    if client.take_lost_transaction() {
                        outbox.send(Event::Exec {
                            session: id,
                            run_id,
                            event: ExecEvent::Message(
                                "The connection had to be reopened, so the server rolled back the open transaction."
                                    .into(),
                            ),
                        });
                    }

                    session.in_transaction = client.in_transaction();
                } else {
                    session.in_transaction = false;
                }

                outbox.send(Event::RunFinished {
                    session: id,
                    run_id,
                    result,
                    elapsed: started.elapsed(),
                    in_transaction: session.in_transaction,
                    connection: session.run_connection,
                });
            }
            SessionCommand::Export {
                run_id,
                sql,
                target,
                connection,
                token,
            } => {
                let started = Instant::now();
                let (query, result) = run_export(&mut session, run_id, &sql, target, connection, &token).await;
                let mut transaction_lost = false;

                if let Some(client) = session.client.as_mut() {
                    transaction_lost = client.take_lost_transaction();
                    session.in_transaction = client.in_transaction();
                }

                let open = session.in_transaction;
                session.check(&query);
                transaction_lost |= open && !session.in_transaction;

                outbox.send(Event::ExportFinished {
                    session: id,
                    run_id,
                    result,
                    elapsed: started.elapsed(),
                    in_transaction: session.in_transaction,
                    transaction_lost,
                });
            }
            SessionCommand::Explain {
                run_id,
                sql,
                read_only,
                token,
            } => {
                let started = Instant::now();
                let number = session.client.as_ref().map(DbClient::connection_number);
                let result = run_explain(&mut session, &sql, read_only, &token).await;
                let mut transaction_lost = false;

                if let Some(client) = session.client.as_mut() {
                    transaction_lost = client.take_lost_transaction();
                    session.in_transaction = client.in_transaction();
                }

                let open = session.in_transaction;
                session.check(&result);
                transaction_lost |= open && !session.in_transaction;
                let now = session.client.as_ref().map(DbClient::connection_number);

                outbox.send(Event::Explained {
                    session: id,
                    run_id,
                    result,
                    elapsed: started.elapsed(),
                    in_transaction: session.in_transaction,
                    new_connection: number.is_some() && now != number,
                    transaction_lost,
                });
            }
            SessionCommand::EndTransaction(action) => {
                let result = match session.client() {
                    Ok(client) => match action {
                        TxAction::Commit => client.commit().await,
                        TxAction::Rollback => client.rollback().await,
                    },
                    Err(error) => Err(error),
                };
                session.in_transaction = session.client.as_ref().is_some_and(DbClient::in_transaction);
                session.check(&result);
                outbox.send(Event::TransactionEnded {
                    session: id,
                    action,
                    result,
                    in_transaction: session.in_transaction,
                });
            }
            SessionCommand::LoadDatabases => {
                let result = session.with_client(async |c| c.list_databases().await).await;
                outbox.send(Event::Databases { session: id, result });
            }
            SessionCommand::LoadSchemas => {
                let result = session.with_client(async |c| c.list_schemas().await).await;
                outbox.send(Event::Schemas { session: id, result });
            }
            SessionCommand::LoadObjects(schema) => {
                let result = session.with_client(async |c| c.list_objects(&schema).await).await;
                outbox.send(Event::Objects {
                    session: id,
                    schema,
                    result,
                });
            }
            SessionCommand::LoadColumns(schema) => {
                let result = session.with_client(async |c| c.list_columns(&schema).await).await;
                outbox.send(Event::Columns {
                    session: id,
                    schema,
                    result,
                });
            }
            SessionCommand::LoadDetail { schema, table } => {
                let result = session
                    .with_client(async |c| c.table_detail(&schema, &table).await)
                    .await;
                outbox.send(Event::Detail {
                    session: id,
                    schema,
                    table,
                    result,
                });
            }
            SessionCommand::LoadRoutines(schema) => {
                let result = session.with_client(async |c| c.list_routines(&schema).await).await;
                outbox.send(Event::Routines {
                    session: id,
                    schema,
                    result,
                });
            }
            SessionCommand::LoadScript {
                request_id,
                schema,
                object,
            } => {
                let result = session
                    .with_client(async |c| c.create_script(&schema, &object).await)
                    .await;
                outbox.send(Event::Script { request_id, result });
            }
            SessionCommand::Apply {
                run_id,
                statements,
                token,
            } => {
                let result = session.with_client(async |c| c.apply(&statements, &token).await).await;

                if let Some(client) = session.client.as_mut() {
                    // The answer says it, so the next run must not.
                    client.take_lost_transaction();
                    session.in_transaction = client.in_transaction();
                }

                outbox.send(Event::Applied {
                    session: id,
                    run_id,
                    result,
                    in_transaction: session.in_transaction,
                });
            }
            SessionCommand::FetchValue { request_id, statement } => {
                let result = session.with_client(async |c| c.fetch_value(&statement).await).await;
                outbox.send(Event::Value {
                    session: id,
                    request_id,
                    result,
                });
            }
        }
    }

    refuse_waiting(id, commands, &outbox);

    if let Some(mut client) = session.client.take() {
        if session.in_transaction {
            let _ = client.rollback().await;
        }

        client.close().await;
    }
}

/// The rows of a tab stay locked until its changes are answered, also when
/// the session ends before their turn comes.
fn refuse_waiting(id: SessionId, mut commands: mpsc::UnboundedReceiver<SessionCommand>, outbox: &Outbox) {
    commands.close();

    while let Ok(command) = commands.try_recv() {
        if let SessionCommand::Apply { run_id, .. } = command {
            let result = Err(DbError::new("The connection was closed first."));
            outbox.send(Event::Applied {
                session: id,
                run_id,
                result,
                in_transaction: false,
            });
        }
    }
}

async fn run_batch(
    session: &mut Session,
    run_id: u64,
    sql: &str,
    options: &ExecOptions,
    manual: bool,
    token: &CancellationToken,
) -> Result<(), DbError> {
    if token.is_cancelled() {
        return Err(DbError::cancelled());
    }

    let id = session.id;
    let outbox = session.outbox.clone();

    if !session.in_transaction {
        make_ready(session, manual, token).await?;
    }

    let mut sink = move |event: ExecEvent| {
        outbox.send(Event::Exec {
            session: id,
            run_id,
            event,
        });
    };

    session.run_connection = session.client.as_ref().map(DbClient::connection_number);
    let outcome = session.client()?.execute(sql, options, &mut sink, token).await;
    let now = session.client.as_ref().map(DbClient::connection_number);

    // A lost connection or transaction has its own message.
    if now != session.run_connection && !session.in_transaction && !outcome.as_ref().is_err_and(|error| error.lost) {
        sink(ExecEvent::Message(CONNECTION_REPLACED.into()));
    }

    outcome
}

/// Makes sure that the connection works, and opens a transaction if asked.
async fn make_ready(session: &mut Session, begin: bool, token: &CancellationToken) -> DbResult<()> {
    // A ping or reconnect can hang on a dead network: Cancel stops the wait.
    let prepare = async {
        session.ensure_alive().await?;

        if begin {
            session.client()?.begin().await?;
            session.in_transaction = true;
        }

        Ok(())
    };

    tokio::select! {
        biased;
        _ = token.cancelled() => {
            // A half-sent ping or BEGIN leaves the connection out of step.
            session.client = None;
            Err(DbError::cancelled())
        }
        prepared = prepare => prepared,
    }
}

/// Returns what happened to the query, for the state of the session, and to
/// the file, for the user. It never runs the query a second time by itself.
async fn run_export(
    session: &mut Session,
    run_id: u64,
    sql: &str,
    target: PathBuf,
    connection: Option<u64>,
    token: &CancellationToken,
) -> (DbResult<()>, DbResult<Exported>) {
    if token.is_cancelled() {
        return (Ok(()), Err(DbError::cancelled()));
    }

    if let Err(reason) = guard::check_export(session.request.connection.engine, sql) {
        return (Ok(()), Err(DbError::new(reason)));
    }

    if !session.in_transaction
        && let Err(error) = make_ready(session, false, token).await
    {
        return (Err(error.clone()), Err(error));
    }

    let id = session.id;
    let outbox = session.outbox.clone();
    let client = match session.client() {
        Ok(client) => client,
        Err(error) => return (Err(error.clone()), Err(error)),
    };

    if connection.is_some_and(|number| number != client.connection_number()) {
        return (Ok(()), Err(DbError::new(OTHER_CONNECTION)));
    }

    let report = move |progress| {
        outbox.send(Event::ExportProgress {
            session: id,
            run_id,
            progress,
        });
    };
    client.export_to_file(sql, target, token, report).await
}

/// Opens no transaction, also in Manual mode, and never asks twice.
async fn run_explain(
    session: &mut Session,
    sql: &str,
    read_only: bool,
    token: &CancellationToken,
) -> Result<Plan, DbError> {
    if token.is_cancelled() {
        return Err(DbError::cancelled());
    }

    guard::check_plan(session.request.connection.engine, sql, read_only).map_err(DbError::new)?;

    if !session.in_transaction {
        make_ready(session, false, token).await?;
    }

    session.client()?.explain(sql, token).await
}

const OTHER_CONNECTION: &str = "The connection was replaced since this query ran, so its temporary tables and \
                                settings are gone. Run the query again, then export.";

/// Checks the ports now and every few seconds; sleeps while there are none.
async fn probe_loop(mut probes: watch::Receiver<Vec<Probe>>, outbox: Outbox) {
    loop {
        let list = probes.borrow_and_update().clone();
        // A new list starts afresh: the UI forgot what it knew of edited ones.
        let mut last: HashMap<&str, bool> = HashMap::new();

        loop {
            let checks = list.iter().map(|probe| async move {
                let connect = tokio::net::TcpStream::connect((probe.host.as_str(), probe.port));
                let up = matches!(tokio::time::timeout(PROBE_TIMEOUT, connect).await, Ok(Ok(_)));
                (probe.key.as_str(), up)
            });

            for (key, up) in futures_util::future::join_all(checks).await {
                if last.insert(key, up) != Some(up) {
                    outbox.send(Event::Probe {
                        key: key.to_owned(),
                        up,
                    });
                }
            }

            let next_check = async {
                if list.is_empty() {
                    std::future::pending::<()>().await;
                }

                tokio::time::sleep(PROBE_EVERY).await;
            };

            tokio::select! {
                changed = probes.changed() => match changed {
                    Ok(()) => break,
                    Err(_) => return,
                },
                () = next_check => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_new_probe_list_is_checked_at_once_and_reported_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let probe = Probe {
            key: "a".into(),
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        };
        let (events, received) = std::sync::mpsc::channel();
        let notify = Arc::new(tokio::sync::Notify::new());
        let repaint = notify.clone();
        let outbox = Outbox {
            events,
            repaint: Arc::new(move || repaint.notify_one()),
        };
        let (list, probes) = watch::channel(Vec::new());
        tokio::spawn(probe_loop(probes, outbox));

        for _ in 0..2 {
            list.send(vec![probe.clone()]).unwrap();
            tokio::time::timeout(PROBE_EVERY, notify.notified()).await.unwrap();
            assert!(matches!(received.try_recv(), Ok(Event::Probe { up: true, .. })));
        }
    }

    #[tokio::test]
    async fn changes_that_still_wait_are_answered_when_the_session_ends() {
        // A server that takes connections and never says a word.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

        for closed_while_opening in [true, false] {
            let (events, received) = std::sync::mpsc::channel();
            let notify = Arc::new(tokio::sync::Notify::new());
            let repaint = notify.clone();
            let outbox = Outbox {
                events,
                repaint: Arc::new(move || repaint.notify_one()),
            };
            let request = ConnectRequest {
                connection: crate::config::Connection {
                    engine: crate::config::Engine::Postgres,
                    host: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                    ..Default::default()
                },
                password: None,
                database: None,
                ca_path: None,
                timeout: Duration::from_millis(300),
            };
            let (commands, queue) = mpsc::unbounded_channel();
            assert!(commands.send(SessionCommand::Reconnect).is_ok());
            let apply = SessionCommand::Apply {
                run_id: 7,
                statements: Vec::new(),
                token: CancellationToken::new(),
            };
            assert!(commands.send(apply).is_ok());
            let closed = CancellationToken::new();
            let task = tokio::spawn(session_task(1, request, queue, closed.clone(), outbox));

            if !closed_while_opening {
                notify.notified().await;
                assert!(matches!(received.try_recv(), Ok(Event::Opened { result: Err(_), .. })));
            }

            closed.cancel();
            tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .unwrap()
                .unwrap();
            let answers = received.try_iter().filter_map(|event| match event {
                Event::Applied { run_id, result, .. } => Some((run_id, result.is_err())),
                _ => None,
            });
            assert_eq!(answers.collect::<Vec<_>>(), [(7, true)]);
        }
    }

    #[tokio::test]
    async fn cancelled_queued_run_preserves_transaction_state() {
        let (events, _) = std::sync::mpsc::channel();
        let mut session = Session {
            id: 1,
            request: ConnectRequest {
                connection: crate::config::Connection::default(),
                password: None,
                database: None,
                ca_path: None,
                timeout: PING_TIMEOUT,
            },
            client: None,
            last_used: Instant::now(),
            in_transaction: true,
            transaction_lost: false,
            run_connection: None,
            outbox: Outbox {
                events,
                repaint: Arc::new(|| {}),
            },
        };
        let closed = CancellationToken::new();
        let token = closed.child_token();
        closed.cancel();

        let error = run_batch(&mut session, 1, "SELECT 1", &ExecOptions::default(), true, &token)
            .await
            .unwrap_err();

        assert!(error.is_cancelled());
        assert!(session.in_transaction);
    }
}
