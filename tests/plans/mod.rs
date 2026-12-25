//! Estimated plans on the live servers. Above all: asking for one runs nothing.

use std::time::{Duration, Instant};

use dbfinch::config::Engine;
use dbfinch::db::{ConnectRequest, DbClient, DbError, ExecOptions};
use dbfinch::guard::{MYSQL_FUNCTIONS, MYSQL_WORDS, MYSQL_WORDS_WITHOUT_SPACE, check_plan};
use dbfinch::plan::Plan;
use dbfinch::worker::{Command, Event, WorkerHandle};
use tokio_util::sync::CancellationToken;

use crate::common::*;

const OPEN: &str = "Commit or roll back the open transaction first.";

struct Dialect {
    engine: Engine,
    /// Creates `plan_rows (id, note)` with three rows, the empty `plan_log (a)`,
    /// and a temporary table `kept` with one row. Whatever writes to
    /// `plan_rows` or is called also writes to `plan_log`.
    setup: &'static [&'static str],
    rows: &'static str,
    log: &'static str,
    kept: &'static str,
    /// Opens a transaction without BEGIN, and puts the setting back.
    implicit: [&'static str; 2],
    begin: &'static str,
    /// Accepted by the guard. `{rows}` and `{log}` are the tables.
    plans: &'static [&'static str],
    /// Refused by the guard, and still harmless when they reach the server.
    past_the_guard: &'static [&'static str],
    /// Makes others wait who want to plan with `{rows}`, until the second.
    block: [&'static str; 2],
}

const SQL_SERVER: Dialect = Dialect {
    engine: Engine::SqlServer,
    setup: &[
        "CREATE TABLE dbo.plan_rows (id int NOT NULL PRIMARY KEY, note nvarchar(50) NULL)",
        "INSERT INTO dbo.plan_rows VALUES (1, N'one'), (2, N'two'), (3, NULL)",
        "CREATE TABLE dbo.plan_log (a int NOT NULL)",
        "CREATE TRIGGER dbo.plan_trigger ON dbo.plan_rows AFTER INSERT, UPDATE, DELETE AS INSERT INTO dbo.plan_log VALUES (1)",
        "CREATE PROCEDURE dbo.plan_write AS INSERT INTO dbo.plan_log VALUES (2)",
        "CREATE TABLE #kept (a int); INSERT INTO #kept VALUES (7)",
    ],
    rows: "dbo.plan_rows",
    log: "dbo.plan_log",
    kept: "SELECT a FROM #kept",
    implicit: ["SET IMPLICIT_TRANSACTIONS ON", "SET IMPLICIT_TRANSACTIONS OFF"],
    begin: "BEGIN TRAN",
    plans: &[
        "SELECT * FROM {rows} r JOIN #kept k ON k.a = r.id",
        "INSERT INTO {rows} VALUES (9, N'日本')",
        "UPDATE {rows} SET note = NULL",
        "DELETE FROM {rows} WHERE id < 3;",
        "-- first\nWITH d AS (SELECT * FROM {rows}) DELETE FROM d -- last",
        "MERGE INTO {rows} t USING #kept k ON k.a = t.id WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT (id) VALUES (k.a);",
        "DECLARE @a int = 1 DELETE FROM {rows} WHERE id = @a IF @a = 1 DELETE FROM {rows}",
        "SELECT * INTO dbo.plan_new FROM {rows}",
        "DELETE FROM {rows}; DELETE FROM {rows}\nGO\n",
        "INSERT INTO {rows} (id) SELECT 10 + a FROM #kept OPTION (MAXDOP 1)",
    ],
    past_the_guard: &[
        "EXEC dbo.plan_write",
        "plan_write",
        "BEGIN TRAN; DELETE FROM {rows}; COMMIT",
        "EXEC('SET SHOWPLAN_XML OFF'); DELETE FROM {rows}",
        "SET SHOWPLAN_XML OFF; DELETE FROM {rows}",
        "WAITFOR DELAY '00:00:20'; DELETE FROM {rows}",
        "EXEC sp_executesql N'DELETE FROM dbo.plan_rows'",
        "CREATE TABLE dbo.plan_new (a int); DROP TABLE {rows}; TRUNCATE TABLE {rows}",
        "SELECT 1\nGO\nDELETE FROM {rows}",
        "",
    ],
    block: ["BEGIN TRAN; ALTER TABLE dbo.plan_rows ADD more int NULL", "ROLLBACK"],
};

const POSTGRES: Dialect = Dialect {
    engine: Engine::Postgres,
    setup: &[
        "CREATE TABLE jbdb_scratch.plan_rows (id int NOT NULL PRIMARY KEY, note varchar(50) NULL)",
        "INSERT INTO jbdb_scratch.plan_rows VALUES (1, 'one'), (2, 'two'), (3, NULL)",
        "CREATE TABLE jbdb_scratch.plan_log (a int NOT NULL)",
        "CREATE FUNCTION jbdb_scratch.plan_write() RETURNS int LANGUAGE plpgsql VOLATILE AS \
         $$ BEGIN INSERT INTO jbdb_scratch.plan_log VALUES (1); RETURN 1; END $$",
        "CREATE FUNCTION jbdb_scratch.plan_lies() RETURNS int LANGUAGE plpgsql IMMUTABLE AS \
         $$ BEGIN RETURN jbdb_scratch.plan_write(); END $$",
        "CREATE TEMP TABLE kept AS SELECT 7 AS a",
    ],
    rows: "jbdb_scratch.plan_rows",
    log: "jbdb_scratch.plan_log",
    kept: "SELECT a FROM kept",
    implicit: ["", ""],
    begin: "BEGIN",
    plans: &[
        "SELECT * FROM {rows} r JOIN kept k ON k.a = r.id",
        "INSERT INTO {rows} VALUES (9, '日本')",
        "UPDATE {rows} SET note = NULL",
        "DELETE FROM {rows} WHERE id < 3;",
        "-- first\nWITH d AS (DELETE FROM {rows} RETURNING *) SELECT * FROM d -- last",
        "SELECT jbdb_scratch.plan_write()",
        "SELECT * FROM {rows} WHERE id = jbdb_scratch.plan_write()",
        "(SELECT 1) UNION ALL (SELECT id FROM {rows})",
        "VALUES (1), (2)",
    ],
    past_the_guard: &[
        "SELECT 1; DELETE FROM {rows}",
        "ANALYZE DELETE FROM {rows}",
        "(ANALYZE) DELETE FROM {rows}",
        "EXPLAIN ANALYZE DELETE FROM {rows}",
        "SELECT 1; COMMIT; DELETE FROM {rows}",
        "CREATE TABLE jbdb_scratch.plan_new AS SELECT jbdb_scratch.plan_write()",
        "SELECT * FROM {rows} WHERE id = $1",
        "",
    ],
    block: [
        "BEGIN; LOCK TABLE jbdb_scratch.plan_rows IN ACCESS EXCLUSIVE MODE",
        "ROLLBACK",
    ],
};

const MYSQL: Dialect = Dialect {
    engine: Engine::MySql,
    setup: &[
        "CREATE TABLE plan_rows (id int NOT NULL PRIMARY KEY, note varchar(50) NULL)",
        "INSERT INTO plan_rows VALUES (1, 'one'), (2, 'two'), (3, NULL)",
        "CREATE TABLE plan_log (a int NOT NULL) ENGINE = MyISAM",
        "CREATE FUNCTION plan_write() RETURNS int DETERMINISTIC MODIFIES SQL DATA BEGIN INSERT INTO plan_log VALUES (1); RETURN 1; END",
        "CREATE TRIGGER plan_trigger AFTER DELETE ON plan_rows FOR EACH ROW INSERT INTO plan_log VALUES (2)",
        "CREATE TEMPORARY TABLE kept AS SELECT 7 AS a",
    ],
    rows: "plan_rows",
    log: "plan_log",
    kept: "SELECT a FROM kept",
    implicit: ["SET autocommit = 0", "SET autocommit = 1"],
    begin: "START TRANSACTION",
    plans: &[
        "SELECT * FROM {rows} r JOIN kept k ON k.a = r.id",
        "INSERT INTO {rows} VALUES (9, '日本')",
        "REPLACE INTO {rows} VALUES (1, 'new')",
        "UPDATE {rows} SET note = NULL",
        "DELETE FROM {rows}",
        "DELETE FROM {rows} WHERE id < 3;",
        "DELETE r FROM {rows} r JOIN kept k ON k.a <> r.id",
        "-- first\nWITH d AS (SELECT 1 AS id) DELETE FROM {rows} WHERE id IN (SELECT id FROM d) -- last",
        "INSERT INTO {rows} (id, note) SELECT id + 10, UPPER(note) FROM {rows}",
        "(SELECT 1) UNION ALL (SELECT id FROM {rows})",
    ],
    past_the_guard: &[
        "SELECT 1; DELETE FROM {rows}",
        "ANALYZE DELETE FROM {rows}",
        "EXPLAIN DELETE FROM {rows}",
        "CALL nothing()",
        "CREATE TABLE plan_new AS SELECT plan_write()",
        "SELECT 1 /*! ; DELETE FROM {rows} */",
        "",
    ],
    block: ["LOCK TABLES plan_rows WRITE", "UNLOCK TABLES"],
};

impl Dialect {
    fn text(&self, sql: &str) -> String {
        sql.replace("{rows}", self.rows).replace("{log}", self.log)
    }

    /// Nothing has run: the rows, the log, the temporary table and the
    /// transaction are as they were, and the next query gives rows.
    async fn check(&self, client: &mut DbClient, rows: &str, after: &str) {
        let count = format!(
            "SELECT CONCAT((SELECT COUNT(*) FROM {}), '-', (SELECT COUNT(*) FROM {}), '-', (SELECT COUNT(*) FROM {} WHERE note IN ('one', 'two')))",
            self.rows, self.log, self.rows
        );
        assert_eq!(scalar(client, &count).await.as_deref(), Some(rows), "after {after}");
        assert_eq!(scalar(client, self.kept).await.as_deref(), Some("7"), "after {after}");
    }
}

async fn explain(client: &mut DbClient, sql: &str) -> Result<Plan, DbError> {
    let started = Instant::now();
    let plan = client.explain(sql, &CancellationToken::new()).await;
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{sql} took {:?}",
        started.elapsed()
    );
    assert!(!client.in_transaction() || plan.is_err());
    plan
}

fn cancel_after(milliseconds: u64) -> CancellationToken {
    let token = CancellationToken::new();
    let later = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(milliseconds)).await;
        later.cancel();
    });
    token
}

async fn shared(dialect: &Dialect, request: &ConnectRequest) -> DbClient {
    let mut client = connect(request).await;
    let mut other = connect(request).await;

    for sql in dialect.setup {
        run(&mut client, sql).await;
    }

    let number = client.connection_number();
    dialect.check(&mut client, "3-0-2", "the setup").await;

    for sql in dialect.plans {
        let sql = dialect.text(sql);
        assert_eq!(check_plan(dialect.engine, &sql, false), Ok(()), "{sql}");
        let plan = match explain(&mut client, &sql).await {
            Ok(plan) => plan,
            // With GTIDs, the default since MySQL 9.5, no statement may write to
            // both kinds of tables. The server would not run it either.
            Err(error) if error.message.starts_with("ERROR 1785") => {
                dialect.check(&mut client, "3-0-2", &sql).await;
                continue;
            }
            Err(error) => panic!("{sql}\n{}", error.message),
        };
        assert_eq!(plan.problem, None, "{sql}\n{}", plan.raw);
        let has_plan = plan
            .statements
            .iter()
            .any(|s| !s.steps.is_empty() || !s.notes.is_empty());
        assert!(has_plan, "{sql}\n{}", plan.raw);
        dialect.check(&mut client, "3-0-2", &sql).await;
    }

    for sql in dialect.past_the_guard {
        let sql = dialect.text(sql);
        assert!(
            check_plan(dialect.engine, &sql, false).is_err() || sql.contains("$1"),
            "{sql}"
        );
        let _ = explain(&mut client, &sql).await;
        dialect.check(&mut client, "3-0-2", &sql).await;
    }

    // An error says where, and leaves nothing behind.
    let error = explain(&mut client, &format!("SELECT 1 AS a,\n nope FROM {}", dialect.rows))
        .await
        .unwrap_err();
    assert!(error.message.contains("nope"), "{}", error.message);
    // MySQL tells the line only for its syntax errors.
    assert!(
        error.line == Some(2) || dialect.engine == Engine::MySql,
        "{:?}",
        error.line
    );
    assert!(!error.lost);
    dialect.check(&mut client, "3-0-2", "an error").await;

    transactions(dialect, &mut client).await;
    stops(dialect, &mut client, &mut other).await;
    assert_eq!(client.connection_number(), number, "the connection is still the same");
    client
}

/// No plan while a transaction is open, however it was opened.
async fn transactions(dialect: &Dialect, client: &mut DbClient) {
    let insert = dialect.text("INSERT INTO {rows} VALUES (4, 'one')");
    let delete = dialect.text("DELETE FROM {rows} WHERE id = 4");
    let clear = dialect.text("DELETE FROM {log}");
    let select = dialect.text("SELECT * FROM {rows}");

    for open in ["", dialect.begin, dialect.implicit[0]] {
        if open.is_empty() {
            client.begin().await.unwrap();
        } else {
            run(client, open).await;
        }

        run(client, &insert).await;

        // PostgreSQL has no such setting. DBFinch does not know of a
        // transaction that SQL Server opened by itself, so the server is asked.
        if client.in_transaction() || !open.is_empty() {
            for sql in [select.as_str(), "SELECT nope", "SELECT ("] {
                let error = explain(client, sql).await.unwrap_err();
                assert_eq!(error.message, OPEN, "{open}: {sql}");
                assert!(client.in_transaction());
            }

            client.commit().await.unwrap();
        }

        if open == dialect.implicit[0] && !open.is_empty() {
            // The plan itself must not open one either.
            for sql in [&select, &delete] {
                explain(client, sql).await.unwrap();
                assert!(!client.in_transaction());
            }

            run(client, dialect.implicit[1]).await;
        }

        assert_eq!(
            scalar(client, &dialect.text("SELECT COUNT(*) FROM {rows}"))
                .await
                .as_deref(),
            Some("4"),
            "{open}"
        );
        run(client, &delete).await;
        run(client, &clear).await;
        client.commit().await.ok();
    }

    dialect.check(client, "3-0-2", "the transactions").await;
}

async fn stops(dialect: &Dialect, client: &mut DbClient, other: &mut DbClient) {
    let select = dialect.text("SELECT * FROM {rows}");
    let stopped = CancellationToken::new();
    stopped.cancel();
    let error = client.explain(&select, &stopped).await.unwrap_err();
    assert!(error.is_cancelled(), "{}", error.message);
    dialect.check(client, "3-0-2", "an early stop").await;

    run(other, dialect.block[0]).await;
    let started = Instant::now();
    let error = client.explain(&select, &cancel_after(700)).await.unwrap_err();
    assert!(error.is_cancelled(), "{}", error.message);
    let took = started.elapsed();
    assert!(
        took > Duration::from_millis(600) && took < Duration::from_secs(4),
        "{took:?}"
    );
    run(other, dialect.block[1]).await;
    dialect.check(client, "3-0-2", "a stop").await;
    explain(client, &select).await.unwrap();
}

pub async fn sql_server(request: &ConnectRequest) {
    let mut client = shared(&SQL_SERVER, request).await;
    assert_eq!(
        scalar(&mut client, "SELECT COUNT(*) FROM sys.tables WHERE name = 'plan_new'")
            .await
            .unwrap(),
        "0"
    );

    // The plan is whole although the session cuts texts, and the setting stays.
    run(&mut client, "SET TEXTSIZE 100").await;
    run(&mut client, "SET XACT_ABORT ON").await;
    let before = scalar(
        &mut client,
        "SELECT CONCAT(@@TEXTSIZE, '-', @@OPTIONS, '-', @@LOCK_TIMEOUT)",
    )
    .await;
    assert!(before.as_ref().unwrap().starts_with("100-"));
    let plan = explain(&mut client, "SELECT * FROM dbo.plan_rows WHERE id = 1")
        .await
        .unwrap();
    assert_eq!(plan.statements[0].steps[0].name, "Clustered Index Seek");
    explain(&mut client, "SELECT nope").await.unwrap_err();
    let after = scalar(
        &mut client,
        "SELECT CONCAT(@@TEXTSIZE, '-', @@OPTIONS, '-', @@LOCK_TIMEOUT)",
    )
    .await;
    assert_eq!(after, before);

    // With XACT_ABORT on, a wrong name would roll this back.
    client.begin().await.unwrap();
    run(&mut client, "INSERT INTO dbo.plan_log VALUES (5)").await;
    assert_eq!(
        explain(&mut client, "SELECT * FROM nope").await.unwrap_err().message,
        OPEN
    );
    assert_eq!(
        scalar(&mut client, "SELECT COUNT(*) FROM dbo.plan_log")
            .await
            .as_deref(),
        Some("1")
    );
    client.rollback().await.unwrap();
    run(&mut client, "SET XACT_ABORT OFF; SET TEXTSIZE -1").await;

    // Lines count from the top of the editor, also behind a GO.
    let error = explain(&mut client, "GO\n\nSELECT 1 AS a,\n nope FROM dbo.plan_rows")
        .await
        .unwrap_err();
    assert_eq!(error.line, Some(4), "{}", error.message);

    // A user who may read, but not see plans.
    run(
        &mut client,
        "CREATE USER plan_reader WITHOUT LOGIN; GRANT SELECT TO plan_reader",
    )
    .await;
    run(&mut client, "EXECUTE AS USER = 'plan_reader'").await;
    let error = explain(&mut client, "SELECT * FROM dbo.plan_rows").await.unwrap_err();
    assert!(
        error.message.contains("no permission to see plans"),
        "{}",
        error.message
    );
    client.begin().await.unwrap();
    assert_eq!(
        explain(&mut client, "SELECT * FROM dbo.plan_rows")
            .await
            .unwrap_err()
            .message,
        OPEN
    );
    assert!(client.in_transaction());
    client.rollback().await.unwrap();
    assert_eq!(
        scalar(&mut client, "SELECT COUNT(*) FROM dbo.plan_rows")
            .await
            .as_deref(),
        Some("3")
    );
    run(&mut client, "REVERT").await;

    // Only here, but not in the other database that the query names.
    run(&mut client, "GRANT SHOWPLAN TO plan_reader").await;
    run(&mut client, "EXECUTE AS USER = 'plan_reader'").await;
    explain(&mut client, "SELECT * FROM dbo.plan_rows").await.unwrap();
    explain(&mut client, "SELECT * FROM msdb.dbo.sysjobs")
        .await
        .unwrap_err();
    assert_eq!(
        scalar(&mut client, "SELECT COUNT(*) FROM dbo.plan_rows")
            .await
            .as_deref(),
        Some("3")
    );
    run(&mut client, "REVERT").await;

    // The user turned it on: messages, and no end of the app.
    run(&mut client, "SET SHOWPLAN_XML ON").await;
    let error = explain(&mut client, "SELECT 1").await.unwrap_err();
    assert!(error.message.contains("SET SHOWPLAN_XML OFF"), "{}", error.message);
    run(&mut client, "BEGIN TRAN; SELECT 1; COMMIT").await;
    let _ = client.begin().await;
    let _ = client.commit().await;
    let _ = client.rollback().await;
    run(&mut client, "SET SHOWPLAN_XML OFF").await;
    assert_eq!(scalar(&mut client, "SELECT 1").await.as_deref(), Some("1"));
    let _ = client.rollback().await;
    explain(&mut client, "SELECT 1").await.unwrap();

    // The guard refuses this. The server would then only read what follows,
    // also the OFF, and every later run would silently do nothing.
    let mut stuck = connect(request).await;
    let error = explain(&mut stuck, "SET PARSEONLY ON").await.unwrap_err();
    assert!(error.lost, "{}", error.message);
    // This one would stay, and the user would not know.
    let mut changed = connect(request).await;
    let error = explain(&mut changed, "SET QUOTED_IDENTIFIER OFF").await.unwrap_err();
    assert!(error.lost && error.message.contains("settings"), "{}", error.message);

    for setting in ["NOEXEC", "PARSEONLY"] {
        run(&mut client, &format!("SET {setting} ON")).await;
        explain(&mut client, "SELECT 1").await.unwrap_err();
        run(&mut client, &format!("SET {setting} OFF")).await;
        explain(&mut client, "SELECT 1").await.unwrap();
    }

    // A table without a clustered index.
    run(
        &mut client,
        "CREATE TABLE dbo.plan_heap (a int, b int); CREATE INDEX a ON dbo.plan_heap (a)",
    )
    .await;
    let sql = "SELECT b FROM dbo.plan_heap WITH (INDEX (a)) WHERE a = 1";
    let plan = explain(&mut client, sql).await.unwrap();
    assert!(
        plan.statements[0].steps.iter().any(|step| step.name == "RID Lookup"),
        "{}",
        plan.raw
    );

    // The name of a database can look like two names.
    let dot = "[jbdb_scratch.dot]";
    run(&mut client, &format!("DROP DATABASE IF EXISTS {dot}")).await;
    run(&mut client, &format!("CREATE DATABASE {dot}")).await;
    let mut dotted = connect(&with_database(request, "jbdb_scratch.dot")).await;
    explain(&mut dotted, "SELECT 1 AS a WHERE 1 = 1").await.unwrap();
    dotted.close().await;
    let alone = format!("ALTER DATABASE {dot} SET SINGLE_USER WITH ROLLBACK IMMEDIATE");
    run(&mut client, &alone).await;
    run(&mut client, &format!("DROP DATABASE {dot}")).await;

    through_the_worker(&SQL_SERVER, request);
}

pub async fn postgres(request: &ConnectRequest) {
    let mut client = shared(&POSTGRES, request).await;
    let tables = "SELECT COUNT(*) FROM pg_tables WHERE tablename = 'plan_new'";
    assert_eq!(scalar(&mut client, tables).await.as_deref(), Some("0"));

    // The server calls this one while it plans. In a transaction that can
    // write, it would leave a row.
    let error = explain(
        &mut client,
        "SELECT * FROM jbdb_scratch.plan_rows WHERE id = jbdb_scratch.plan_lies()",
    )
    .await
    .unwrap_err();
    assert!(error.message.contains("read-only transaction"), "{}", error.message);
    POSTGRES.check(&mut client, "3-0-2", "the function that lies").await;

    let error = explain(&mut client, "SELECT * FROM jbdb_scratch.plan_rows WHERE id = $1")
        .await
        .unwrap_err();
    assert!(error.message.starts_with("Replace $1"), "{}", error.message);

    // A failed transaction stays the user's.
    run(&mut client, "BEGIN").await;
    let (_, failed) = run_with(
        &mut client,
        "SELECT nope",
        ExecOptions::default(),
        &CancellationToken::new(),
    )
    .await;
    failed.unwrap_err();
    assert_eq!(explain(&mut client, "SELECT 1").await.unwrap_err().message, OPEN);
    assert!(client.in_transaction());
    client.rollback().await.unwrap();

    run(
        &mut client,
        "SET lock_timeout = '77s'; SET search_path = jbdb_scratch, pg_temp",
    )
    .await;
    explain(&mut client, "SELECT * FROM plan_rows").await.unwrap();
    assert_eq!(scalar(&mut client, "SHOW lock_timeout").await.as_deref(), Some("77s"));
    assert_eq!(
        scalar(&mut client, "SHOW transaction_read_only").await.as_deref(),
        Some("off")
    );

    // Without a limit, a plan could wait for a lock for ever.
    let mut other = connect(request).await;
    run(&mut other, POSTGRES.block[0]).await;
    let error = explain(&mut client, "SELECT * FROM plan_rows").await.unwrap_err();
    assert!(error.message.contains("lock timeout"), "{}", error.message);
    run(&mut other, POSTGRES.block[1]).await;
    explain(&mut client, "SELECT * FROM plan_rows").await.unwrap();

    through_the_worker(&POSTGRES, request);
}

pub async fn mysql(request: &ConnectRequest) {
    let mut client = shared(&MYSQL, request).await;
    let number = client.connection_number();
    let tables = "SELECT COUNT(*) FROM information_schema.tables WHERE table_name = 'plan_new'";
    assert_eq!(scalar(&mut client, tables).await.as_deref(), Some("0"));

    // The driver would close the connection over the missing value.
    let error = explain(&mut client, "SELECT * FROM plan_rows WHERE id = ?")
        .await
        .unwrap_err();
    assert!(error.message.starts_with("Replace ?"), "{}", error.message);
    MYSQL.check(&mut client, "3-0-2", "a question mark").await;

    functions_of_mysql(&mut client).await;

    // A plain DELETE has no tree, so it comes from the other format.
    let plan = explain(&mut client, "DELETE FROM plan_rows WHERE id = 1")
        .await
        .unwrap();
    assert!(plan.statements[0].steps[0].name.starts_with("Delete ("), "{}", plan.raw);

    // Locks, the last number and the settings of the session stay.
    run(&mut client, "DO GET_LOCK('dbfinch_plan', 0), LAST_INSERT_ID(42)").await;
    run(&mut client, "CREATE TABLE plan_other (a int)").await;
    run(&mut client, "LOCK TABLES plan_rows WRITE").await;

    for sql in ["SELECT * FROM plan_rows", "UPDATE plan_rows SET note = NULL"] {
        explain(&mut client, sql).await.unwrap();
        let (_, other_table) = run_with(
            &mut client,
            "SELECT * FROM plan_other",
            ExecOptions::default(),
            &CancellationToken::new(),
        )
        .await;
        assert!(
            other_table.unwrap_err().message.contains("1100"),
            "the table lock is gone"
        );
    }

    run(&mut client, "UNLOCK TABLES").await;
    let state = "SELECT CONCAT(IS_USED_LOCK('dbfinch_plan') = CONNECTION_ID(), LAST_INSERT_ID(), @@autocommit, @@transaction_read_only)";
    assert_eq!(scalar(&mut client, state).await.as_deref(), Some("14210"));
    run(&mut client, "SET autocommit = 0").await;
    explain(&mut client, "SELECT * FROM plan_rows").await.unwrap();
    assert_eq!(scalar(&mut client, "SELECT @@autocommit").await.as_deref(), Some("0"));
    run(&mut client, "INSERT INTO plan_rows VALUES (5, NULL)").await;
    client.rollback().await.unwrap();
    run(&mut client, "SET autocommit = 1").await;

    // A row that another session changes: a join write waits for it.
    let mut other = connect(request).await;
    other.begin().await.unwrap();
    run(&mut other, "UPDATE plan_rows SET note = 'x' WHERE id = 2").await;
    let sql = "DELETE r FROM plan_rows r JOIN kept k ON r.id = 2";
    let error = client.explain(sql, &cancel_after(700)).await.unwrap_err();
    assert!(error.is_cancelled(), "{}", error.message);
    other.rollback().await.unwrap();
    MYSQL.check(&mut client, "3-0-2", "a locked row").await;

    // Of the session, and not of a write in a transaction that is read-only.
    run(&mut client, "SET SESSION TRANSACTION READ ONLY").await;
    let error = explain(&mut client, "DELETE FROM plan_rows WHERE id = 1")
        .await
        .unwrap_err();
    assert!(error.message.starts_with("ERROR 1792"), "{}", error.message);
    explain(&mut client, "SELECT * FROM plan_rows").await.unwrap();
    run(&mut client, "SET SESSION TRANSACTION READ WRITE").await;

    // The newer format, which is the default since 9.5, has no steps for it.
    let version = "SHOW VARIABLES LIKE 'explain_json_format_version'";
    let (rows, _) = run_with(&mut client, version, ExecOptions::default(), &CancellationToken::new()).await;

    if rows.results.iter().any(|result| result.table.row_count() > 0) {
        run(
            &mut client,
            "SET SESSION explain_json_format_version = 2, sql_select_limit = 0",
        )
        .await;
        let plan = explain(&mut client, "DELETE FROM plan_rows WHERE id = 1")
            .await
            .unwrap();
        assert!(
            plan.problem.is_none() && !plan.statements[0].steps.is_empty(),
            "{}",
            plan.raw
        );
        run(&mut client, "SET SESSION sql_select_limit = DEFAULT").await;
        let now = scalar(&mut client, "SELECT @@explain_json_format_version").await;
        assert_eq!(now.as_deref(), Some("2"));
    }

    assert_eq!(client.connection_number(), number);
    let kill = "SELECT CAST(MAX(id) AS CHAR) FROM information_schema.processlist WHERE db = DATABASE() AND id <> CONNECTION_ID()";
    let worker = through_the_worker(&MYSQL, request);
    let id = scalar(&mut client, kill).await.expect("the connection of the worker");
    run(&mut client, &format!("KILL {id}")).await;
    // The tab must learn that its settings and temporary tables are gone.
    worker.send(Command::Explain {
        session: 1,
        run_id: 7,
        sql: "SELECT 1".into(),
        read_only: false,
    });

    loop {
        let event = worker.events.recv_timeout(Duration::from_secs(20)).expect("an event");

        if let Event::Explained { new_connection, .. } = event {
            assert!(new_connection);
            break;
        }
    }
}

/// MySQL runs a function while it plans when that gives it a constant. What
/// the function does to a MyISAM table, a lock or a variable is not undone.
async fn functions_of_mysql(client: &mut DbClient) {
    for sql in [
        "CREATE FUNCTION plan_lock() RETURNS int DETERMINISTIC RETURN GET_LOCK('plan_lock', 0)",
        "CREATE FUNCTION plan_variable() RETURNS int DETERMINISTIC BEGIN SET @plan = 1; RETURN 1; END",
        "CREATE VIEW plan_view AS SELECT id FROM plan_rows WHERE id IN (plan_write(), 2)",
        "CREATE FUNCTION `count`(a int) RETURNS int DETERMINISTIC BEGIN SET @plan = a; RETURN 1; END",
        "CREATE FUNCTION `upper`(a text) RETURNS int DETERMINISTIC BEGIN SET @plan = 3; RETURN 1; END",
        "SET @plan = NULL",
    ] {
        run(client, sql).await;
    }

    // The guard lets only names through that this server has itself.
    let known = MYSQL_FUNCTIONS.iter().map(|name| format!("`{name}`()"));
    let words = MYSQL_WORDS.iter().chain(MYSQL_WORDS_WITHOUT_SPACE);

    for call in known.chain(words.map(|name| format!("{name}()"))) {
        let sql = format!("SELECT {call}");
        let (_, end) = run_with(client, &sql, ExecOptions::default(), &CancellationToken::new()).await;
        let message = end.err().map(|error| error.message).unwrap_or_default();
        let unknown = ["ERROR 1305", "ERROR 1630", "ERROR 1046"];
        assert!(
            !unknown.iter().any(|code| message.starts_with(code)),
            "{sql}: {message}"
        );
    }

    // So a stored function does not run, whatever its name.
    explain(
        client,
        "SELECT id FROM plan_rows WHERE note IN (UPPER('a'), upper ('b'), `upper`('c'))",
    )
    .await
    .unwrap();
    assert_eq!(scalar(client, "SELECT @plan").await, None);

    for sql in ["SELECT `count`(7)", "SELECT count (7)"] {
        assert!(check_plan(Engine::MySql, sql, false).is_err());
        run(client, sql).await;
        assert_eq!(scalar(client, "SELECT @plan").await.as_deref(), Some("7"), "{sql}");
        run(client, "SET @plan = NULL").await;
    }

    // In these modes the guard and the server can see different texts.
    let hidden = "DELETE FROM plan_rows WHERE note <> '\\' AND id IN (plan_write(), 2) -- '";
    let quoted = "SELECT 1 AS \"\\\", id FROM plan_rows WHERE id IN (plan_variable(), 2) -- \"";

    for (mode, sql) in [("NO_BACKSLASH_ESCAPES", hidden), ("ANSI_QUOTES", quoted)] {
        assert_eq!(check_plan(Engine::MySql, sql, false), Ok(()));
        run(
            client,
            &format!("SET SESSION sql_mode = '{mode}', sql_select_limit = 0"),
        )
        .await;
        let error = explain(client, sql).await.unwrap_err();
        run(client, "SET SESSION sql_mode = DEFAULT, sql_select_limit = DEFAULT").await;
        assert!(error.message.contains(mode), "{}", error.message);
        MYSQL.check(client, "3-0-2", sql).await;
    }

    // The server reads the last byte of the letter and the quote as one letter.
    let hidden = "SELECT 1 AS `中`, 2 AS `, id FROM plan_rows WHERE id IN (plan_variable(), 2) -- `";
    assert_eq!(check_plan(Engine::MySql, hidden, false), Ok(()));
    run(client, "SET character_set_client = gbk").await;
    let error = explain(client, hidden).await.unwrap_err();
    run(client, "SET character_set_client = utf8mb4").await;
    assert!(
        error.message.contains("character_set_client is gbk"),
        "{}",
        error.message
    );
    explain(client, "SELECT * FROM plan_rows WHERE note = '中'")
        .await
        .unwrap();
    assert_eq!(scalar(client, "SELECT @plan").await, None);

    explain(client, "SELECT * FROM plan_rows WHERE note = 'a\\'b'")
        .await
        .unwrap();

    // Inside a view it is not found, but a query cannot write.
    let error = explain(client, "SELECT * FROM plan_view").await.unwrap_err();
    assert!(
        error.message.contains("calls a function that writes"),
        "{}",
        error.message
    );
    MYSQL.check(client, "3-0-2", "a view that writes").await;
    let state = "SELECT CAST(CONCAT(IS_FREE_LOCK('plan_lock'), COALESCE(@plan, '-')) AS CHAR)";
    assert_eq!(scalar(client, state).await.as_deref(), Some("1-"));
}

/// The guard is checked again there, and a plan opens no transaction.
fn through_the_worker(dialect: &Dialect, request: &ConnectRequest) -> WorkerHandle {
    let delete = dialect.text("DELETE FROM {rows}");
    let select = dialect.text("SELECT * FROM {rows}");
    let worker = dbfinch::worker::start(std::sync::Arc::new(|| {}));
    worker.send(Command::Open {
        session: 1,
        request: request.clone(),
    });
    let ask = |run_id: u64, sql: &str, read_only: bool| {
        worker.send(Command::Explain {
            session: 1,
            run_id,
            sql: sql.into(),
            read_only,
        });
    };
    let answer = |wanted: u64| loop {
        let event = worker.events.recv_timeout(Duration::from_secs(20)).expect("an event");

        if let Event::Explained {
            run_id,
            result,
            in_transaction,
            new_connection,
            transaction_lost,
            ..
        } = event
        {
            assert_eq!(run_id, wanted);
            assert!(!new_connection && !transaction_lost);
            break (result, in_transaction);
        }
    };

    ask(1, &delete, false);
    let (plan, open) = answer(1);
    assert!(!plan.unwrap().statements[0].steps.is_empty());
    assert!(!open);

    ask(2, &delete, true);
    assert!(answer(2).0.unwrap_err().message.starts_with("Read-only connection: "));
    ask(3, &select, true);
    answer(3).0.unwrap();
    let two = match dialect.engine {
        Engine::SqlServer => format!("SELECT 1\nGO\n{delete}"),
        Engine::Postgres | Engine::MySql => format!("SELECT 1; {delete}"),
    };
    ask(4, &two, false);
    assert!(answer(4).0.unwrap_err().message.starts_with("Only one "));

    // A typed BEGIN: the answer tells that a transaction is open.
    worker.send(Command::Execute {
        session: 1,
        run_id: 5,
        sql: format!("{}; {delete}", dialect.begin),
        options: ExecOptions::default(),
        manual: false,
    });
    ask(6, "SELECT 1", false);
    let (plan, open) = answer(6);
    assert_eq!(plan.unwrap_err().message, OPEN);
    assert!(open);
    worker
}
