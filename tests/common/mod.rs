//! Shared helpers for the integration tests. Each engine's test database comes
//! from an env var holding a URL; a missing var skips that engine's tests.

#![allow(dead_code)]

use std::time::Duration;

use dbfinch::config::{Connection, EnvTag, TlsMode, parse_connection_url};
use dbfinch::db::{ConnectRequest, DbClient, DbError, ExecEvent, ExecOptions};
use dbfinch::result::{Capped, ColumnMeta, ResultTable};
use tokio_util::sync::CancellationToken;

pub const MSSQL: &str = "JBDB_TEST_MSSQL";
pub const PG: &str = "JBDB_TEST_PG";
pub const MYSQL: &str = "JBDB_TEST_MYSQL";

/// Builds a request from the env var, or prints why the test is skipped.
/// `?trust=1` in the URL tags the connection Local and skips certificate checks.
pub fn request(var: &str) -> Option<ConnectRequest> {
    let url = match std::env::var(var) {
        Ok(url) if !url.trim().is_empty() => url,
        _ => {
            eprintln!("SKIPPED: {var} is not set, so these tests did not run.");
            return None;
        }
    };

    let parsed = parse_connection_url(&url).expect("test URL parses");
    let trust = url.contains("trust=1");
    let connection = Connection {
        name: format!("test {var}"),
        engine: parsed.engine,
        host: parsed.host,
        port: parsed.port,
        database: parsed.database,
        user: parsed.user,
        env: if trust { EnvTag::Local } else { EnvTag::Other },
        tls: dbfinch::config::TlsSettings {
            mode: parsed.tls_mode,
            trust_server_cert: trust && parsed.tls_mode == TlsMode::Verify,
            ..Default::default()
        },
        ..Default::default()
    };

    Some(ConnectRequest {
        connection,
        password: parsed.password,
        database: None,
        ca_path: None,
        timeout: Duration::from_secs(15),
    })
}

pub fn with_database(request: &ConnectRequest, database: &str) -> ConnectRequest {
    let mut copy = request.clone();
    copy.database = Some(database.to_owned());
    copy
}

pub async fn connect(request: &ConnectRequest) -> DbClient {
    match DbClient::connect(request).await {
        Ok((client, _)) => client,
        Err(error) => panic!("connect failed: {}", error.message),
    }
}

/// One result set as it arrived.
#[derive(Default)]
pub struct Collected {
    pub columns: Vec<ColumnMeta>,
    pub table: ResultTable,
    pub capped: Option<Capped>,
}

#[derive(Default)]
pub struct Run {
    pub results: Vec<Collected>,
    pub affected: Vec<(String, u64)>,
    pub messages: Vec<String>,
}

impl Run {
    pub fn cell(&self, result: usize, row: usize, col: usize) -> Option<String> {
        self.results[result].table.get(row, col).map(str::to_owned)
    }
}

pub async fn run_with(
    client: &mut DbClient,
    sql: &str,
    options: ExecOptions,
    cancel: &CancellationToken,
) -> (Run, Result<(), DbError>) {
    let mut run = Run::default();
    let outcome = {
        let mut sink = |event: ExecEvent| match event {
            ExecEvent::ResultStarted { columns } => run.results.push(Collected {
                table: ResultTable::new(columns.clone()),
                columns,
                capped: None,
            }),
            ExecEvent::Rows(batch) => run.results.last_mut().unwrap().table.append(batch),
            ExecEvent::ResultFinished { capped, .. } => run.results.last_mut().unwrap().capped = capped,
            ExecEvent::Affected { statement, rows } => run.affected.push((statement, rows)),
            ExecEvent::Message(message) => run.messages.push(message),
        };
        client.execute(sql, &options, &mut sink, cancel).await
    };
    (run, outcome)
}

pub async fn run(client: &mut DbClient, sql: &str) -> Run {
    let (run, outcome) = run_with(client, sql, ExecOptions::default(), &CancellationToken::new()).await;

    if let Err(error) = outcome {
        panic!("query failed: {sql}\n{}", error.message);
    }

    run
}

pub async fn scalar(client: &mut DbClient, sql: &str) -> Option<String> {
    run(client, sql).await.cell(0, 0, 0)
}
