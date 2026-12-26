//! Integration tests against the test databases (see PLAN.md "Tests").
//! Each engine runs one test that sets up a scratch area, runs every check in
//! order, and removes the scratch area at the end.

mod common;
mod exports;
mod plans;
mod schema;

use std::time::{Duration, Instant};

use common::*;
use dbfinch::config::Engine;
use dbfinch::db::{DbClient, ExecEvent, ExecOptions, ObjectKind};
use dbfinch::result::{CUT_MARK, Capped};
use dbfinch::worker::{Command, Event};
use tokio_util::sync::CancellationToken;

/// Engine-specific SQL used by the shared checks.
struct Dialect {
    engine: Engine,
    /// Schema the scratch tables live in, as the tree shows it.
    schema: &'static str,
    /// Table name prefix: `jbdb_scratch.` where the schema is not the default.
    prefix: &'static str,
    create_table: &'static str,
    create_view: &'static str,
    types_query: &'static str,
    many_rows: &'static str,
    sleep: &'static str,
    open_transactions: Option<&'static str>,
    /// A transaction typed by the user in auto-commit mode.
    typed_begin: &'static str,
}

const MSSQL_DIALECT: Dialect = Dialect {
    engine: Engine::SqlServer,
    schema: "dbo",
    prefix: "dbo.",
    create_table: "CREATE TABLE dbo.people (id int NOT NULL PRIMARY KEY, name nvarchar(50) NULL, score decimal(10,2) NULL)",
    create_view: "CREATE VIEW dbo.people_view AS SELECT id, name FROM dbo.people",
    types_query: "SELECT CAST(NULL AS int), N'', CAST(12.50 AS decimal(10,2)), CAST('2026-01-02 03:04:05.120' AS datetime2), \
                  CAST('2026-01-02 03:04:05 -05:30' AS datetimeoffset), 0xDEADBEEF, N'日本語 🚀', REPLICATE(CAST('x' AS varchar(max)), 5000), \
                  CAST(1 AS bit), N'NULL'",
    many_rows: "SELECT TOP (20000000) a.object_id, a.name, b.name AS other FROM sys.all_objects a CROSS JOIN sys.all_objects b CROSS JOIN sys.all_objects c",
    sleep: "WAITFOR DELAY '00:00:30'",
    open_transactions: Some("SELECT @@TRANCOUNT"),
    typed_begin: "BEGIN TRANSACTION",
};

const PG_DIALECT: Dialect = Dialect {
    engine: Engine::Postgres,
    schema: "jbdb_scratch",
    prefix: "jbdb_scratch.",
    create_table: "CREATE TABLE jbdb_scratch.people (id int NOT NULL PRIMARY KEY, name varchar(50) NULL, score numeric(10,2) NULL)",
    create_view: "CREATE VIEW jbdb_scratch.people_view AS SELECT id, name FROM jbdb_scratch.people",
    types_query: "SELECT NULL::int, ''::text, 12.50::numeric(10,2), '2026-01-02 03:04:05.12'::timestamp, \
                  '2026-01-02 03:04:05-05:30'::timestamptz AT TIME ZONE 'UTC', '\\xdeadbeef'::bytea, '日本語 🚀'::text, repeat('x', 5000), \
                  true, 'NULL'::text",
    many_rows: "SELECT g, md5(g::text) FROM generate_series(1, 2000000) g",
    sleep: "SELECT pg_sleep(30)",
    open_transactions: None,
    typed_begin: "BEGIN",
};

const MYSQL_DIALECT: Dialect = Dialect {
    engine: Engine::MySql,
    schema: "jbdb_scratch",
    prefix: "",
    create_table: "CREATE TABLE people (id int NOT NULL PRIMARY KEY, name varchar(50) NULL, score decimal(10,2) NULL)",
    create_view: "CREATE VIEW people_view AS SELECT id, name FROM people",
    types_query: "SELECT CAST(NULL AS SIGNED), '', CAST(12.50 AS DECIMAL(10,2)), CAST('2026-01-02 03:04:05.12' AS DATETIME(2)), \
                  '2026-01-02 03:04:05', 0xDEADBEEF, '日本語 🚀', REPEAT('x', 5000), true, 'NULL'",
    many_rows: "SELECT a.n + b.n * 10 + c.n * 100 + d.n * 1000 + e.n * 10000 + f.n * 100000 + g.n * 1000000 AS n, MD5(a.n + b.n) AS h \
                FROM (SELECT 0 n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) a \
                CROSS JOIN (SELECT 0 n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) b \
                CROSS JOIN (SELECT 0 n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) c \
                CROSS JOIN (SELECT 0 n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) d \
                CROSS JOIN (SELECT 0 n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) e \
                CROSS JOIN (SELECT 0 n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) f \
                CROSS JOIN (SELECT 0 n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) g",
    sleep: "SELECT SLEEP(30)",
    open_transactions: None,
    typed_begin: "START TRANSACTION",
};

#[tokio::test]
async fn sql_server() {
    let Some(base) = request(MSSQL) else {
        return;
    };

    let mut master = connect(&base).await;
    run(
        &mut master,
        "IF DB_ID('jbdb_scratch') IS NOT NULL BEGIN ALTER DATABASE jbdb_scratch SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE jbdb_scratch; END",
    )
    .await;
    run(&mut master, "CREATE DATABASE jbdb_scratch").await;

    let scratch = with_database(&base, "jbdb_scratch");
    exercise(&MSSQL_DIALECT, &scratch).await;
    sql_server_extras(&scratch).await;
    sql_server_stop_keeps_the_session(&scratch).await;
    sql_server_stop_inside_a_large_row(&scratch).await;
    sql_server_stops_a_loop_of_updates(&scratch).await;
    exports::sql_server(&scratch).await;
    plans::sql_server(&scratch).await;
    schema::sql_server(&scratch).await;

    run(
        &mut master,
        "ALTER DATABASE jbdb_scratch SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE jbdb_scratch",
    )
    .await;
}

#[tokio::test]
async fn postgres() {
    let Some(base) = request(PG) else {
        return;
    };

    let mut admin = connect(&base).await;
    run(&mut admin, "DROP SCHEMA IF EXISTS jbdb_scratch CASCADE").await;
    run(&mut admin, "CREATE SCHEMA jbdb_scratch").await;

    exercise(&PG_DIALECT, &base).await;
    postgres_read_only(&base).await;
    postgres_failed_commit(&base).await;
    postgres_cancel_while_waiting_for_a_lock(&base).await;
    postgres_cancel_while_edits_are_saved(&base).await;
    postgres_text_that_is_not_utf8(&base).await;
    postgres_many_notices(&base).await;
    postgres_late_cancel(&base).await;
    postgres_writes_are_not_cut_short(&base).await;
    exports::postgres(&base).await;
    plans::postgres(&base).await;
    schema::postgres(&base).await;

    run(&mut admin, "DROP SCHEMA IF EXISTS jbdb_scratch CASCADE").await;
}

#[tokio::test]
async fn mysql() {
    let Some(base) = request(MYSQL) else {
        return;
    };

    let mut admin = connect(&base).await;
    run(&mut admin, "DROP DATABASE IF EXISTS jbdb_scratch").await;
    run(&mut admin, "CREATE DATABASE jbdb_scratch").await;

    let scratch = with_database(&base, "jbdb_scratch");
    exercise(&MYSQL_DIALECT, &scratch).await;
    mysql_read_only(&scratch).await;
    exports::mysql(&scratch).await;
    plans::mysql(&scratch).await;
    schema::mysql(&scratch).await;

    run(&mut admin, "DROP DATABASE IF EXISTS jbdb_scratch").await;
}

async fn exercise(dialect: &Dialect, request: &dbfinch::db::ConnectRequest) {
    let engine = dialect.engine;
    let (mut client, info) = DbClient::connect(request).await.expect("connects");
    eprintln!(
        "{engine:?}: connected in {} ms, {}",
        info.elapsed.as_millis(),
        info.product
    );
    assert!(!info.product.is_empty());

    // Schema objects.
    run(&mut client, dialect.create_table).await;
    run(&mut client, dialect.create_view).await;

    let schemas = client.list_schemas().await.expect("schemas");
    assert!(
        schemas.iter().any(|s| s == dialect.schema),
        "{engine:?} schemas: {schemas:?}"
    );

    let databases = client.list_databases().await.expect("databases");
    assert!(!databases.is_empty());

    let objects = client.list_objects(dialect.schema).await.expect("objects");
    let table = objects.iter().find(|o| o.name == "people").expect("table listed");
    assert_eq!(table.kind, ObjectKind::Table);
    let view = objects.iter().find(|o| o.name == "people_view").expect("view listed");
    assert_eq!(view.kind, ObjectKind::View);

    let columns = client.list_columns(dialect.schema).await.expect("columns");
    let id = columns
        .iter()
        .find(|c| c.table == "people" && c.name == "id")
        .expect("id column");
    assert!(id.primary_key);
    assert!(!id.nullable);
    let name = columns
        .iter()
        .find(|c| c.table == "people" && c.name == "name")
        .expect("name column");
    assert!(!name.primary_key);
    assert!(name.nullable);
    assert!(name.type_name.contains("50"), "{engine:?}: {}", name.type_name);

    // Cell formatting.
    let types = run(&mut client, dialect.types_query).await;
    let cell = |col| types.cell(0, 0, col);
    assert_eq!(cell(0), None, "{engine:?}: NULL");
    assert_eq!(cell(1).as_deref(), Some(""), "{engine:?}: empty string");
    assert_eq!(cell(2).as_deref(), Some("12.50"), "{engine:?}: decimal");
    assert_eq!(
        cell(3).as_deref(),
        Some("2026-01-02 03:04:05.12"),
        "{engine:?}: datetime"
    );
    let zoned = cell(4).unwrap();
    assert!(zoned.starts_with("2026-01-02"), "{engine:?}: zoned {zoned}");
    assert_eq!(cell(5).as_deref(), Some("0xDEADBEEF"), "{engine:?}: binary");
    assert_eq!(cell(6).as_deref(), Some("日本語 🚀"), "{engine:?}: unicode");
    let long = cell(7).unwrap();
    assert!(long.ends_with(CUT_MARK), "{engine:?}: long text cut");
    assert!(long.len() < 4200);
    assert!(
        matches!(cell(8).as_deref(), Some("1") | Some("true")),
        "{engine:?}: bool {:?}",
        cell(8)
    );
    assert_eq!(cell(9).as_deref(), Some("NULL"), "{engine:?}: text NULL is not a null");
    assert!(types.results[0].columns[2].kind.right_aligned());

    // Several result sets and rows affected.
    let prefix = dialect.prefix;
    let several = run(
        &mut client,
        &format!(
            "INSERT INTO {prefix}people (id, name, score) VALUES (1, 'Ada', 1.5); \
             INSERT INTO {prefix}people (id, name, score) VALUES (2, 'Grace', 2.5); \
             SELECT id, name FROM {prefix}people ORDER BY id; SELECT COUNT(*) FROM {prefix}people"
        ),
    )
    .await;
    assert_eq!(several.results.len(), 2, "{engine:?}: two result sets");
    assert_eq!(several.results[0].table.row_count(), 2);
    assert_eq!(several.cell(1, 0, 0).as_deref(), Some("2"));
    assert_eq!(
        several.affected.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
        vec![1, 1],
        "{engine:?}: rows affected {:?}",
        several.affected
    );

    // Error with a line number.
    let (_, outcome) = run_with(
        &mut client,
        "SELECT 1;\nSELECT * FROM no_such_table_here",
        ExecOptions::default(),
        &CancellationToken::new(),
    )
    .await;
    let error = outcome.expect_err("missing table fails");
    assert!(!error.lost);
    assert_eq!(error.line, Some(2), "{engine:?}: error line in {}", error.message);

    // Row cap: stop reading at the cap, stop the query at once.
    let started = Instant::now();
    let options = ExecOptions {
        row_cap: 1_000,
        ..Default::default()
    };
    let (capped, outcome) = run_with(&mut client, dialect.many_rows, options, &CancellationToken::new()).await;
    outcome.expect("capped run ends cleanly");
    assert_eq!(capped.results[0].table.row_count(), 1_000);
    assert_eq!(capped.results[0].capped, Some(Capped::RowCap(1_000)));
    eprintln!(
        "{engine:?}: capped at 1,000 rows in {} ms",
        started.elapsed().as_millis()
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{engine:?}: cap stops quickly"
    );
    assert_eq!(
        scalar(&mut client, "SELECT 1").await.as_deref(),
        Some("1"),
        "{engine:?}: usable after cap"
    );

    if let Some(sql) = dialect.open_transactions {
        assert_eq!(
            scalar(&mut client, sql).await.as_deref(),
            Some("0"),
            "no transaction left open"
        );
    }

    // 50,000 rows stay small.
    let options = ExecOptions {
        row_cap: 50_000,
        ..Default::default()
    };
    let (big, outcome) = run_with(&mut client, dialect.many_rows, options, &CancellationToken::new()).await;
    outcome.expect("50k run");
    let table = &big.results[0].table;
    assert_eq!(table.row_count(), 50_000);
    eprintln!(
        "{engine:?}: 50,000 rows hold {:.1} MB of cell data",
        table.bytes() as f64 / 1_048_576.0
    );
    assert!(table.bytes() < 20 * 1_048_576);

    // Cancel a long query: stops within 2 s and the connection still works.
    for sql in [dialect.sleep, dialect.many_rows] {
        let token = CancellationToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            canceller.cancel();
        });
        let options = ExecOptions {
            row_cap: 50_000_000,
            byte_budget: usize::MAX,
            ..Default::default()
        };
        let started = Instant::now();
        let (_, outcome) = run_with(&mut client, sql, options, &token).await;
        let took = started.elapsed();
        eprintln!(
            "{engine:?}: cancel of `{}` took {} ms",
            sql.chars().take(20).collect::<String>(),
            took.as_millis()
        );
        assert!(outcome.is_err(), "{engine:?}: cancelled run reports it");
        assert!(
            took < Duration::from_millis(2_500),
            "{engine:?}: cancel within 2 s, took {took:?}"
        );
        assert_eq!(
            scalar(&mut client, "SELECT 1").await.as_deref(),
            Some("1"),
            "{engine:?}: usable after cancel"
        );
    }

    // Transactions: manual rollback, manual commit, auto-commit.
    let count_sql = format!("SELECT COUNT(*) FROM {prefix}people");
    client.begin().await.expect("begin");
    run(
        &mut client,
        &format!("INSERT INTO {prefix}people (id, name) VALUES (10, 'Rolled back')"),
    )
    .await;
    assert_eq!(scalar(&mut client, &count_sql).await.as_deref(), Some("3"));
    client.rollback().await.expect("rollback");
    assert_eq!(
        scalar(&mut client, &count_sql).await.as_deref(),
        Some("2"),
        "{engine:?}: rollback"
    );

    client.begin().await.expect("begin");
    run(
        &mut client,
        &format!("INSERT INTO {prefix}people (id, name) VALUES (11, 'Kept')"),
    )
    .await;
    client.commit().await.expect("commit");

    let mut other = connect(request).await;
    assert_eq!(
        scalar(&mut other, &count_sql).await.as_deref(),
        Some("3"),
        "{engine:?}: commit seen elsewhere"
    );
    run(&mut client, &format!("DELETE FROM {prefix}people WHERE id = 11")).await;
    assert_eq!(
        scalar(&mut other, &count_sql).await.as_deref(),
        Some("2"),
        "{engine:?}: auto-commit"
    );

    transaction_state(dialect, &mut client, &mut other).await;
    byte_budget_per_run(dialect, &mut client).await;

    // Edits applied in one transaction.
    edits(dialect, &mut client, &mut other).await;
    cancelled_edits(dialect, request, &mut client, &mut other).await;
    cancelled_scripts(dialect, request, &mut client, &mut other).await;
    copied_inserts_run(dialect, &mut client).await;

    client.close().await;
    other.close().await;
}

/// The transaction state follows the server, and a stopped or failed
/// statement does not end the user's transaction.
async fn transaction_state(dialect: &Dialect, client: &mut DbClient, other: &mut DbClient) {
    let engine = dialect.engine;
    let prefix = dialect.prefix;
    let count_sql = format!("SELECT COUNT(*) FROM {prefix}people");

    // Manual transaction: a capped read and a failed statement keep it.
    client.begin().await.expect("begin");
    run(
        client,
        &format!("INSERT INTO {prefix}people (id, name) VALUES (20, 'In the transaction')"),
    )
    .await;
    let spid = if engine == Engine::SqlServer {
        scalar(client, "SELECT @@SPID").await
    } else {
        None
    };
    let options = ExecOptions {
        row_cap: 10,
        ..Default::default()
    };
    let (capped, outcome) = run_with(client, dialect.many_rows, options, &CancellationToken::new()).await;
    outcome.expect("capped read in a transaction");
    assert_eq!(capped.results[0].capped, Some(Capped::RowCap(10)));
    if engine == Engine::SqlServer {
        let next = run(client, "SELECT TOP (12) @@SPID AS session_id FROM sys.all_objects").await;
        assert_eq!(
            next.results[0].table.row_count(),
            12,
            "row limit was scoped to the capped read"
        );
        assert_eq!(next.results[0].columns[0].name, "session_id");
        assert_eq!(next.cell(0, 0, 0), spid, "the same server session survived the cap");
    }
    let (_, outcome) = run_with(
        client,
        "SELECT * FROM no_such_table_here",
        ExecOptions::default(),
        &CancellationToken::new(),
    )
    .await;
    assert!(outcome.is_err());
    assert!(client.in_transaction(), "{engine:?}: still in the transaction");
    assert_eq!(
        scalar(client, &count_sql).await.as_deref(),
        Some("3"),
        "{engine:?}: transaction survived the cap and the error"
    );
    client.rollback().await.expect("rollback");
    assert_eq!(scalar(client, &count_sql).await.as_deref(), Some("2"));

    // A transaction typed in auto-commit mode is noticed and can be
    // committed with the Commit button.
    run(
        client,
        &format!(
            "{}; INSERT INTO {prefix}people (id, name) VALUES (21, 'Typed')",
            dialect.typed_begin
        ),
    )
    .await;
    assert!(client.in_transaction(), "{engine:?}: typed BEGIN noticed");

    // SQL Server readers wait for the open insert's lock; skip the peek there.
    if engine != Engine::SqlServer {
        assert_eq!(
            scalar(other, &count_sql).await.as_deref(),
            Some("2"),
            "not committed yet"
        );
    }

    client.commit().await.expect("commit a typed transaction");
    assert!(!client.in_transaction());
    assert_eq!(
        scalar(other, &count_sql).await.as_deref(),
        Some("3"),
        "{engine:?}: committed"
    );

    // A COMMIT typed in a manual transaction ends it.
    client.begin().await.expect("begin");
    run(client, &format!("DELETE FROM {prefix}people WHERE id = 21")).await;
    run(client, "COMMIT").await;
    assert!(!client.in_transaction(), "{engine:?}: typed COMMIT noticed");
    assert_eq!(scalar(other, &count_sql).await.as_deref(), Some("2"));
}

/// The byte budget covers all result sets collected by the run.
async fn byte_budget_per_run(dialect: &Dialect, client: &mut DbClient) {
    let engine = dialect.engine;
    let options = ExecOptions {
        row_cap: 50_000_000,
        byte_budget: 300_000,
        ..Default::default()
    };
    let sql = format!("{}; {}; SELECT 1", dialect.many_rows, dialect.many_rows);
    let (budget, outcome) = run_with(client, &sql, options, &CancellationToken::new()).await;
    outcome.expect("budget run ends cleanly");
    assert_eq!(
        budget.results.len(),
        1,
        "{engine:?}: only the capped result is collected"
    );
    assert_eq!(budget.results[0].capped, Some(Capped::ByteBudget));
    let warning = if engine == Engine::MySql {
        "Later statements may have executed"
    } else {
        "did not run"
    };
    assert!(
        budget.messages.iter().any(|m| m.contains(warning)),
        "{engine:?}: expected a cap warning in {:?}",
        budget.messages
    );
    assert_eq!(
        scalar(client, "SELECT 1").await.as_deref(),
        Some("1"),
        "{engine:?}: usable after the budget stop"
    );
}

async fn edits(dialect: &Dialect, client: &mut DbClient, other: &mut DbClient) {
    use dbfinch::editsql::{EditTarget, RowEdit, apply_statements, fetch_value_statement};

    let engine = dialect.engine;
    let target = EditTarget {
        engine,
        schema: if engine == Engine::MySql {
            String::new()
        } else {
            dialect.schema.to_owned()
        },
        table: "people".into(),
        key_columns: vec!["id".into()],
        column_types: vec![
            ("id".into(), "int".into()),
            ("name".into(), "varchar(50)".into()),
            ("score".into(), "numeric(10,2)".into()),
        ],
    };
    let edits = vec![
        RowEdit::Update {
            key: vec![Some("1".into())],
            changes: vec![("name".into(), Some("Ada L.".into())), ("score".into(), None)],
        },
        RowEdit::Insert {
            values: vec![
                ("id".into(), Some("3".into())),
                ("name".into(), Some("Linus".into())),
                ("score".into(), Some("3.25".into())),
            ],
        },
        RowEdit::Delete {
            key: vec![Some("2".into())],
        },
    ];
    let statements = apply_statements(&target, &edits);
    let counts = client
        .apply(&statements, &CancellationToken::new())
        .await
        .expect("edits apply");
    assert_eq!(counts, vec![1, 1, 1], "{engine:?}: one row each");

    let prefix = dialect.prefix;
    let rows = run(
        other,
        &format!("SELECT id, name, score FROM {prefix}people ORDER BY id"),
    )
    .await;
    let table = &rows.results[0].table;
    assert_eq!(table.row_count(), 2);
    assert_eq!(table.get(0, 1), Some("Ada L."));
    assert_eq!(table.get(0, 2), None);
    assert_eq!(table.get(1, 0), Some("3"));
    assert_eq!(table.get(1, 2), Some("3.25"));

    // A failing edit rolls back the whole set.
    let bad = vec![
        RowEdit::Update {
            key: vec![Some("1".into())],
            changes: vec![("name".into(), Some("Should not stay".into()))],
        },
        RowEdit::Insert {
            values: vec![
                ("id".into(), Some("3".into())),
                ("name".into(), Some("Duplicate".into())),
            ],
        },
    ];
    assert!(
        client
            .apply(&apply_statements(&target, &bad), &CancellationToken::new())
            .await
            .is_err()
    );
    assert_eq!(
        scalar(other, &format!("SELECT name FROM {prefix}people WHERE id = 1"))
            .await
            .as_deref(),
        Some("Ada L."),
        "{engine:?}: failed apply rolled back"
    );

    // A key that matches no row changes nothing.
    let missing = vec![
        RowEdit::Update {
            key: vec![Some("1".into())],
            changes: vec![("name".into(), Some("Should not stay".into()))],
        },
        RowEdit::Delete {
            key: vec![Some("999".into())],
        },
    ];
    let error = client
        .apply(&apply_statements(&target, &missing), &CancellationToken::new())
        .await
        .expect_err("a key that matches nothing fails");
    assert!(error.message.contains("matched 0 rows"), "{}", error.message);
    assert_eq!(
        scalar(other, &format!("SELECT name FROM {prefix}people WHERE id = 1"))
            .await
            .as_deref(),
        Some("Ada L."),
        "{engine:?}: nothing kept"
    );

    // Setting a value it already has still counts as the one row.
    let same = vec![RowEdit::Update {
        key: vec![Some("1".into())],
        changes: vec![("name".into(), Some("Ada L.".into()))],
    }];
    assert_eq!(
        client
            .apply(&apply_statements(&target, &same), &CancellationToken::new())
            .await
            .expect("same value"),
        vec![1]
    );

    // Inside a manual transaction a failed set undoes only itself.
    client.begin().await.expect("begin");
    run(
        client,
        &format!("INSERT INTO {prefix}people (id, name) VALUES (30, 'Kept in the transaction')"),
    )
    .await;
    assert!(
        client
            .apply(&apply_statements(&target, &bad), &CancellationToken::new())
            .await
            .is_err()
    );
    assert!(client.in_transaction(), "{engine:?}: transaction still open");
    assert_eq!(
        scalar(client, &format!("SELECT name FROM {prefix}people WHERE id = 30"))
            .await
            .as_deref(),
        Some("Kept in the transaction"),
        "{engine:?}: earlier work kept"
    );
    assert_eq!(
        scalar(client, &format!("SELECT name FROM {prefix}people WHERE id = 1"))
            .await
            .as_deref(),
        Some("Ada L."),
        "{engine:?}: the failed set undone"
    );
    client.rollback().await.expect("rollback");

    // The full value of a cut cell.
    run(
        client,
        &format!(
            "UPDATE {prefix}people SET name = '{}' WHERE id = 3",
            "y".repeat(50) // the column is varchar(50); fetch should return it whole
        ),
    )
    .await;
    let fetch = fetch_value_statement(&target, "name", &[Some("3".into())]);
    let value = client.fetch_value(&fetch).await.expect("fetch value");
    assert_eq!(value.as_deref(), Some("y".repeat(50).as_str()));
}

async fn sql_server_extras(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    assert_eq!(
        scalar(&mut client, "SELECT @@LOCK_TIMEOUT").await.as_deref(),
        Some("5000")
    );
    assert_eq!(
        scalar(&mut client, "SELECT APP_NAME()").await.as_deref(),
        Some("DBFinch"),
        "application_name is set"
    );

    // The guard reads query hints as the server does.
    for (sql, value) in [
        (
            "SELECT MAX(object_id) - MAX(object_id) + 1 FROM sys.objects OPTION (HASH GROUP, MAXDOP 1)",
            "1",
        ),
        (
            "WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 500) SELECT MAX(n) FROM r OPTION (MAXRECURSION 0);",
            "500",
        ),
        (
            "SELECT 3 AS n UNION SELECT 3 ORDER BY n OPTION (HASH UNION, RECOMPILE) -- done",
            "3",
        ),
        (
            "SELECT TOP (1) 4 FROM sys.objects OPTION (USE HINT ('DISABLE_OPTIMIZER_ROWGOAL'), MAX_GRANT_PERCENT = 10)",
            "4",
        ),
    ] {
        assert_eq!(dbfinch::guard::check_export(Engine::SqlServer, sql), Ok(()), "{sql}");
        assert_eq!(scalar(&mut client, sql).await.as_deref(), Some(value), "{sql}");
    }

    let printed = run(
        &mut client,
        "PRINT 'Before the rows'; SELECT 42; PRINT 'After the rows';",
    )
    .await;
    assert_eq!(printed.cell(0, 0, 0).as_deref(), Some("42"));
    assert!(
        printed
            .messages
            .iter()
            .any(|message| message.trim() == "Before the rows")
    );
    assert!(
        printed
            .messages
            .iter()
            .any(|message| message.trim() == "After the rows")
    );

    // Variables and blocks run as one batch; GO splits batches.
    let batch = run(
        &mut client,
        "DECLARE @x int = 41;\nSELECT @x + 1;\nGO\nSELECT 'second batch'",
    )
    .await;
    assert_eq!(batch.cell(0, 0, 0).as_deref(), Some("42"));
    assert_eq!(batch.cell(1, 0, 0).as_deref(), Some("second batch"));

    // Error line inside the second GO batch counts from the top of the script.
    let (_, outcome) = run_with(
        &mut client,
        "SELECT 1\nGO\nSELECT 2\nSELECT * FROM no_such_table",
        ExecOptions::default(),
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(outcome.unwrap_err().line, Some(4));

    // NUMERIC wider than 28 digits keeps every digit.
    let numbers = run(
        &mut client,
        "SELECT CAST('12345678901234567890123456789012345678' AS decimal(38,0)), CAST(-0.005 AS decimal(10,3))",
    )
    .await;
    assert_eq!(
        numbers.cell(0, 0, 0).as_deref(),
        Some("12345678901234567890123456789012345678")
    );
    assert_eq!(numbers.cell(0, 0, 1).as_deref(), Some("-0.005"));

    // A temp table outlives the statement that creates it, across runs too.
    let temp = run(
        &mut client,
        "CREATE TABLE #kept (a int); INSERT INTO #kept VALUES (7); SELECT a FROM #kept",
    )
    .await;
    assert_eq!(temp.cell(0, 0, 0).as_deref(), Some("7"));
    assert_eq!(
        scalar(&mut client, "SELECT a FROM #kept").await.as_deref(),
        Some("7"),
        "temp table kept between runs"
    );
    let ddl = run(&mut client, "ALTER TABLE #kept ADD b int; DROP TABLE #kept").await;
    assert_eq!(ddl.affected.len(), 2, "{:?}", ddl.affected);

    // `money` keeps all 19 digits.
    let money = run(
        &mut client,
        "SELECT CAST(922337203685477.5807 AS money), CAST(-922337203685477.5808 AS money), \
         CAST(90071992547409.9301 AS money), CAST(NULL AS money), CAST(12.34 AS smallmoney), \
         CAST(CAST(90071992547409.9301 AS money) AS sql_variant)",
    )
    .await;
    assert_eq!(
        (0..6).map(|col| money.cell(0, 0, col)).collect::<Vec<_>>(),
        [
            Some("922337203685477.5807"),
            Some("-922337203685477.5808"),
            Some("90071992547409.9301"),
            None,
            Some("12.3400"),
            Some("90071992547409.9301"),
        ]
        .map(|text| text.map(str::to_owned))
    );

    // `datetime` ticks are 1/300 s; the text must round-trip to the same tick.
    for text in [
        "2026-01-02 03:04:05.003",
        "2026-01-02 23:59:59.997",
        "2026-01-02 03:04:05.01",
    ] {
        assert_eq!(
            scalar(&mut client, &format!("SELECT CAST('{text}' AS datetime)"))
                .await
                .as_deref(),
            Some(text)
        );
    }

    client.close().await;
}

/// Stopping a query, by Cancel or at a limit, keeps the connection: a new one
/// would lose temp tables and roll the open transaction back.
async fn sql_server_stop_keeps_the_session(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    run(
        &mut client,
        "CREATE TABLE #kept (a int); INSERT INTO #kept VALUES (1), (2)",
    )
    .await;
    let session = scalar(&mut client, "SELECT @@SPID").await;
    let endless = ExecOptions {
        row_cap: 50_000_000,
        byte_budget: usize::MAX,
        ..Default::default()
    };
    let many_rows = MSSQL_DIALECT.many_rows;
    let same_session = "SELECT CONCAT(@@SPID, ' ', (SELECT COUNT(*) FROM #kept))";
    let expected = session.map(|id| format!("{id} 2"));

    let capped = ExecOptions {
        row_cap: 10,
        ..Default::default()
    };
    let (_, outcome) = run_with(&mut client, many_rows, capped, &CancellationToken::new()).await;
    outcome.expect("capped read");
    assert_eq!(scalar(&mut client, same_session).await, expected, "after the row limit");

    // Different delays stop the read at different points of a row.
    for delay in [1, 40, 87, 150, 203, 310] {
        let (_, outcome) = run_with(&mut client, many_rows, endless, &cancel_after(delay)).await;
        assert!(outcome.unwrap_err().is_cancelled(), "after {delay} ms");
        assert_eq!(scalar(&mut client, same_session).await, expected, "after {delay} ms");
    }

    for sql in [
        "WAITFOR DELAY '00:00:20'",
        "SELECT 1; WAITFOR DELAY '00:00:20'; SELECT 2",
    ] {
        let (_, outcome) = run_with(&mut client, sql, endless, &cancel_after(100)).await;
        assert!(outcome.unwrap_err().is_cancelled(), "{sql}");
        assert_eq!(scalar(&mut client, same_session).await, expected, "{sql}");
    }

    // An open transaction survives, and one opened by the stopped run is noticed.
    client.begin().await.expect("begin");
    run(&mut client, "INSERT INTO #kept VALUES (3)").await;
    let (_, outcome) = run_with(&mut client, many_rows, endless, &cancel_after(120)).await;
    assert!(outcome.unwrap_err().is_cancelled());
    assert!(client.in_transaction(), "still in the transaction");
    assert_eq!(
        scalar(&mut client, "SELECT COUNT(*) FROM #kept").await.as_deref(),
        Some("3")
    );
    client.rollback().await.expect("rollback");
    assert_eq!(scalar(&mut client, same_session).await, expected, "after the rollback");

    let typed = format!("BEGIN TRANSACTION; INSERT INTO #kept VALUES (4); {many_rows}");
    let (_, outcome) = run_with(&mut client, &typed, endless, &cancel_after(120)).await;
    assert!(outcome.unwrap_err().is_cancelled());
    assert!(client.in_transaction(), "typed transaction noticed");
    client.rollback().await.expect("rollback of a typed transaction");
    assert_eq!(scalar(&mut client, same_session).await, expected);

    // With XACT_ABORT the server rolls the transaction back when it stops the query.
    run(&mut client, "SET XACT_ABORT ON").await;
    client.begin().await.expect("begin");
    let (_, outcome) = run_with(&mut client, many_rows, endless, &cancel_after(120)).await;
    assert!(outcome.unwrap_err().is_cancelled());
    assert!(!client.in_transaction(), "rolled back by the server");
    assert_eq!(scalar(&mut client, same_session).await, expected, "after XACT_ABORT");

    client.close().await;
}

/// A row can take longer to arrive than Cancel used to wait for it.
async fn sql_server_stop_inside_a_large_row(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(&slowed(request, 16_000_000).await).await;
    let session = scalar(&mut client, "SELECT @@SPID").await;
    let large_rows = "SELECT REPLICATE(CAST('x' AS varchar(max)), 12000000) FROM sys.all_objects";
    let endless = ExecOptions {
        byte_budget: usize::MAX,
        ..Default::default()
    };

    for delay in [200, 1_100] {
        let started = Instant::now();
        let (_, outcome) = run_with(&mut client, large_rows, endless, &cancel_after(delay)).await;
        assert!(outcome.unwrap_err().is_cancelled());
        println!(
            "SqlServer: cancel inside a 12 MB row took {} ms",
            started.elapsed().as_millis()
        );
        assert_eq!(scalar(&mut client, "SELECT @@SPID").await, session, "after {delay} ms");
    }
}

/// Its update counts keep arriving, but no row does.
async fn sql_server_stops_a_loop_of_updates(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    run(&mut client, "CREATE TABLE #loop (n int); INSERT #loop VALUES (0)").await;
    let update = "WHILE 1 = 1 UPDATE #loop SET n = n + 1";
    let after_a_result = format!("SELECT 1 AS started; {update}");

    for endless in [update, &after_a_result, update, &after_a_result] {
        client.begin().await.expect("begin");
        let started = Instant::now();
        let (_, outcome) = run_with(&mut client, endless, ExecOptions::default(), &cancel_after(300)).await;
        assert!(outcome.unwrap_err().is_cancelled());
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(client.in_transaction());
        assert!(scalar(&mut client, "SELECT n FROM #loop").await.is_some());
        client.rollback().await.expect("rollback");
    }
}

/// The server has often finished by the time it gets the cancel, which must
/// not stop the next statement instead.
async fn postgres_late_cancel(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    client.begin().await.expect("begin");
    run(&mut client, "CREATE TEMP TABLE kept (a int)").await;

    for round in 0..200 {
        let options = ExecOptions {
            row_cap: 10,
            ..Default::default()
        };
        let few = "SELECT * FROM generate_series(1, 11)";
        let (_, outcome) = run_with(&mut client, few, options, &CancellationToken::new()).await;
        outcome.unwrap_or_else(|e| panic!("round {round}: {}", e.message));
        assert_eq!(
            scalar(&mut client, "SELECT count(*) FROM kept").await.as_deref(),
            Some("0"),
            "round {round}"
        );
    }

    client.rollback().await.expect("rollback");
}

/// Rows that cannot all be shown say nothing about the write that made them.
async fn postgres_writes_are_not_cut_short(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    run(&mut client, "CREATE TEMP TABLE written (name text)").await;

    for in_transaction in [false, true] {
        if in_transaction {
            client.begin().await.expect("begin");
        }

        run(&mut client, "TRUNCATE written").await;
        let options = ExecOptions {
            row_cap: 10,
            ..Default::default()
        };
        let many = "INSERT INTO written SELECT g::text FROM generate_series(1, 100000) g RETURNING name";
        let (capped, outcome) = run_with(&mut client, many, options, &CancellationToken::new()).await;
        outcome.expect("written");
        assert_eq!(capped.results[0].table.row_count(), 10);
        assert!(capped.results[0].capped.is_some());
        assert_eq!(
            scalar(&mut client, "SELECT count(*) FROM written").await.as_deref(),
            Some("100000")
        );

        run(&mut client, "SET client_encoding TO 'LATIN1'").await;
        let odd = "INSERT INTO written VALUES (chr(233)) RETURNING name";
        let (_, outcome) = run_with(&mut client, odd, ExecOptions::default(), &CancellationToken::new()).await;
        let message = outcome.expect_err("cannot be shown").message;
        assert!(message.contains("The statement ran"), "{message}");
        run(&mut client, "SET client_encoding TO 'UTF8'").await;
        assert_eq!(
            scalar(&mut client, "SELECT count(*) FROM written").await.as_deref(),
            Some("100001")
        );
        assert_eq!(client.in_transaction(), in_transaction);
    }

    client.rollback().await.expect("rollback");
}

/// Whenever the cancel comes, the set is saved whole or not at all, and the
/// answer says which.
async fn cancelled_edits(
    dialect: &Dialect,
    request: &dbfinch::db::ConnectRequest,
    client: &mut DbClient,
    other: &mut DbClient,
) {
    use dbfinch::editsql::{EditTarget, RowEdit, apply_statements};

    let engine = dialect.engine;
    let table = format!("{}applied", dialect.prefix);
    run(
        client,
        &format!("CREATE TABLE {table} (id int PRIMARY KEY, name varchar(50))"),
    )
    .await;
    run(client, &format!("INSERT INTO {table} VALUES (1, 'old'), (2, 'old')")).await;
    let target = EditTarget {
        engine,
        schema: if engine == Engine::MySql {
            String::new()
        } else {
            dialect.schema.to_owned()
        },
        table: "applied".into(),
        key_columns: vec!["id".into()],
        column_types: vec![("id".into(), "int".into()), ("name".into(), "varchar(50)".into())],
    };
    let rename = |name: &str| {
        let edits = ["1", "2"].map(|id| RowEdit::Update {
            key: vec![Some(id.into())],
            changes: vec![("name".into(), Some(name.into()))],
        });
        apply_statements(&target, &edits)
    };
    let names = format!("SELECT MIN(name) FROM {table} UNION ALL SELECT MAX(name) FROM {table}");
    let stored = async |client: &mut DbClient| {
        let rows = run(client, &names).await;
        [0, 1].map(|row| rows.cell(0, row, 0).unwrap_or_default())
    };

    // The second row is locked, so the first is changed when the cancel comes.
    for in_transaction in [false, true] {
        other.begin().await.expect("begin");
        run(other, &format!("UPDATE {table} SET name = 'locked' WHERE id = 2")).await;

        if in_transaction {
            client.begin().await.expect("begin");
            run(client, &format!("INSERT INTO {table} VALUES (3, 'old')")).await;
        }

        let started = Instant::now();
        let error = client.apply(&rename("new"), &cancel_after(300)).await.unwrap_err();
        assert!(error.is_cancelled(), "{engine:?}: {}", error.message);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{engine:?}: {:?}",
            started.elapsed()
        );
        assert_eq!(client.in_transaction(), in_transaction, "{engine:?}");
        other.rollback().await.expect("rollback");

        if in_transaction {
            let count = format!("SELECT COUNT(*) FROM {table} WHERE name = 'old'");
            assert_eq!(
                scalar(client, &count).await.as_deref(),
                Some("3"),
                "{engine:?}: earlier work kept"
            );
            client.rollback().await.expect("rollback");
        }

        assert_eq!(stored(other).await, ["old", "old"], "{engine:?}");
        // No transaction is left open that would undo or block this.
        run(client, &format!("UPDATE {table} SET name = 'old'")).await;
        assert_eq!(stored(other).await, ["old", "old"], "{engine:?}");
    }

    // The same through the worker, as the app does it.
    other.begin().await.expect("begin");
    run(other, &format!("UPDATE {table} SET name = 'locked' WHERE id = 2")).await;
    let (statements, opened) = (rename("new"), request.clone());
    let answer = tokio::task::spawn_blocking(move || {
        let worker = dbfinch::worker::start(std::sync::Arc::new(|| {}));
        worker.send(Command::Open {
            session: 1,
            request: opened,
        });
        worker.send(Command::Apply {
            session: 1,
            run_id: 7,
            statements,
        });

        loop {
            match worker.events.recv_timeout(Duration::from_secs(20)).expect("an answer") {
                Event::Opened { result, .. } => {
                    result.expect("opens");
                    std::thread::sleep(Duration::from_millis(300));
                    worker.send(Command::Cancel { session: 1 });
                }
                Event::Applied {
                    run_id: 7,
                    result,
                    in_transaction,
                    ..
                } => return (result, in_transaction),
                _ => {}
            }
        }
    });
    let (result, in_transaction) = answer.await.unwrap();
    assert!(result.unwrap_err().is_cancelled() && !in_transaction, "{engine:?}");
    other.rollback().await.expect("rollback");
    assert_eq!(stored(other).await, ["old", "old"], "{engine:?}");

    let before = CancellationToken::new();
    before.cancel();
    assert!(client.apply(&rename("new"), &before).await.unwrap_err().is_cancelled());

    let mut now = "old".to_owned();
    let (mut saved, mut stopped) = (0, 0);

    for round in 0..120_u64 {
        let name = format!("round {round}");
        let token = CancellationToken::new();
        let canceller = token.clone();
        let cancel = tokio::spawn(async move {
            // Busy, because a timer is too coarse for this.
            let started = Instant::now();
            while started.elapsed() < Duration::from_micros(round * 50) {
                tokio::task::yield_now().await;
            }
            canceller.cancel();
        });

        match client.apply(&rename(&name), &token).await {
            Ok(counts) => {
                assert_eq!(counts, [1, 1]);
                now = name;
                saved += 1;
            }
            Err(error) => {
                assert!(error.is_cancelled(), "{engine:?}: {}", error.message);
                stopped += 1;
            }
        }

        cancel.await.unwrap();
        assert_eq!(
            stored(other).await,
            [now.clone(), now.clone()],
            "{engine:?}: round {round}"
        );
        assert!(!client.in_transaction());
    }

    eprintln!("{engine:?}: of 120 edits cancelled at once, {saved} were saved and {stopped} stopped");
    assert!(stopped > 0, "{engine:?}");
    run(client, &format!("DROP TABLE {table}")).await;
}

/// A cancel ends the whole script and not only one of its statements.
async fn cancelled_scripts(
    dialect: &Dialect,
    request: &dbfinch::db::ConnectRequest,
    client: &mut DbClient,
    other: &mut DbClient,
) {
    let engine = dialect.engine;
    let table = format!("{}script", dialect.prefix);
    run(client, &format!("CREATE TABLE {table} (id int)")).await;
    let insert = format!("INSERT INTO {table} VALUES (1);\n");
    let count = format!("SELECT COUNT(*) FROM {table}");
    let options = ExecOptions::default();

    // While a later statement runs.
    let slow = match engine {
        // SLEEP hides that it was stopped, so the script would go on.
        Engine::MySql => {
            "SELECT COUNT(*) FROM information_schema.collations a, information_schema.collations b, \
             information_schema.collations c, information_schema.collations d WHERE a.id + b.id + c.id < d.id"
        }
        _ => dialect.sleep,
    };
    let script = format!("{insert}{slow};\n{insert}");
    let started = Instant::now();
    let (_, outcome) = run_with(client, &script, options, &cancel_after(400)).await;
    assert!(outcome.unwrap_err().is_cancelled(), "{engine:?}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{engine:?}: {:?}",
        started.elapsed()
    );
    assert_eq!(scalar(other, &count).await.as_deref(), Some("1"), "{engine:?}");

    // Between short ones, at different moments.
    let script = insert.repeat(20_000);

    for ms in [1, 40, 111, 260, 503] {
        run(client, &format!("DELETE FROM {table}")).await;
        let number = client.connection_number();
        let started = Instant::now();
        let (done, outcome) = run_with(client, &script, options, &cancel_after(ms)).await;
        assert!(outcome.unwrap_err().is_cancelled(), "{engine:?}: {ms} ms");
        let late = started.elapsed() - Duration::from_millis(ms);
        let same = client.connection_number() == number;
        eprintln!("{engine:?}: a script stopped {late:?} after the cancel, same connection: {same}");
        assert!(late < Duration::from_secs(3), "{engine:?}: {late:?}");
        let rows: usize = scalar(other, &count).await.unwrap().parse().unwrap();
        // The answer of the last one can get lost in the cancel.
        let answers = done.affected.len();
        assert!(
            (answers..=answers + 1).contains(&rows),
            "{engine:?}: {rows} rows, {answers} answers"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            scalar(other, &count).await,
            Some(rows.to_string()),
            "{engine:?}: it runs on"
        );
    }

    // An open transaction is kept, and with it the connection.
    run(client, &format!("DELETE FROM {table}")).await;
    let number = client.connection_number();
    client.begin().await.expect("begin");
    let (_, outcome) = run_with(client, &script, options, &cancel_after(150)).await;
    assert!(outcome.unwrap_err().is_cancelled(), "{engine:?}");
    assert!(
        client.in_transaction() && client.connection_number() == number,
        "{engine:?}"
    );
    client.rollback().await.expect("rollback");
    assert_eq!(scalar(other, &count).await.as_deref(), Some("0"), "{engine:?}");
    replaced_connection_is_told(request, script).await;

    run(client, &format!("DROP TABLE {table}")).await;
}

/// Its temporary tables are gone then, so the user must learn of it.
async fn replaced_connection_is_told(request: &dbfinch::db::ConnectRequest, script: String) {
    let engine = request.connection.engine;
    let request = request.clone();
    let told = tokio::task::spawn_blocking(move || {
        let worker = dbfinch::worker::start(std::sync::Arc::new(|| {}));
        worker.send(Command::Open { session: 1, request });
        let mut told = false;
        let mut connections = Vec::new();

        for (run_id, sql) in [(1, script), (2, "SELECT 1".into())] {
            worker.send(Command::Execute {
                session: 1,
                run_id,
                sql,
                options: ExecOptions::default(),
                manual: false,
            });
            let mut stop_at = (run_id == 1).then_some(200);

            loop {
                match worker.events.recv_timeout(Duration::from_secs(20)).expect("an event") {
                    Event::Exec {
                        event: ExecEvent::Affected { .. },
                        ..
                    } => {
                        stop_at = stop_at.map(|left: i32| left - 1);

                        if stop_at == Some(0) {
                            worker.send(Command::Cancel { session: 1 });
                        }
                    }
                    Event::Exec {
                        event: ExecEvent::Message(text),
                        ..
                    } => {
                        told |= text == dbfinch::worker::CONNECTION_REPLACED;
                    }
                    Event::RunFinished { result, connection, .. } => {
                        assert_eq!(result.is_err_and(|e| e.is_cancelled()), run_id == 1);
                        connections.push(connection.expect("a connection"));
                        break;
                    }
                    _ => {}
                }
            }
        }

        assert_eq!(told, connections[0] != connections[1]);
        told
    });
    let told = told.await.unwrap();
    eprintln!("{engine:?}: connection replaced by a stop: {told}");
}

/// The error of a late statement in a long script counts too.
async fn mysql_long_script(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    let script = format!("{}SELECT * FROM jbdb_missing", "DO 0;\n".repeat(12_000));
    let (done, outcome) = run_with(&mut client, &script, ExecOptions::default(), &CancellationToken::new()).await;
    let error = outcome.unwrap_err();
    assert!(error.message.contains("jbdb_missing"), "{}", error.message);
    assert_eq!((error.line, done.affected.len()), (Some(12_001), 12_000));
}

/// SLEEP hides that it was stopped, so the script goes on and is stopped again.
async fn mysql_stop_that_is_hidden(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    let number = client.connection_number();
    let script = "DO SLEEP(3); ".repeat(20);
    let started = Instant::now();
    let (_, outcome) = run_with(&mut client, &script, ExecOptions::default(), &cancel_after(300)).await;
    assert!(outcome.unwrap_err().is_cancelled());
    assert!(started.elapsed() < Duration::from_secs(12), "{:?}", started.elapsed());

    // Nothing of it is left on the server, and no late stop hits the next query.
    let left = "SELECT COUNT(*) FROM information_schema.processlist WHERE info LIKE 'DO SLEEP%'";
    assert_eq!(scalar(&mut client, left).await.as_deref(), Some("0"));

    for _ in 0..20 {
        assert_eq!(scalar(&mut client, "SELECT SLEEP(0.02)").await.as_deref(), Some("0"));
    }

    eprintln!(
        "MySql: stopped 20 sleeps in {:?}, same connection: {}",
        started.elapsed(),
        client.connection_number() == number
    );
}

/// The server lets in no second connection that could stop the script.
async fn mysql_stop_that_fails(request: &dbfinch::db::ConnectRequest) {
    let mut admin = connect(request).await;
    run(&mut admin, "DROP USER IF EXISTS jbdb_scratch").await;
    run(&mut admin, "CREATE USER jbdb_scratch WITH MAX_USER_CONNECTIONS 1").await;
    let mut single = request.clone();
    single.connection.user = "jbdb_scratch".into();
    single.connection.database = String::new();
    single.database = None;
    single.password = None;
    let mut client = connect(&single).await;
    let script = "DO 0; DO SLEEP(9); DO 0";
    let (_, outcome) = run_with(&mut client, script, ExecOptions::default(), &cancel_after(200)).await;
    let error = outcome.unwrap_err();
    assert!(
        !error.is_cancelled() && error.message.contains("may still run"),
        "{}",
        error.message
    );
    client.close().await;
    run(&mut admin, "DROP USER jbdb_scratch").await;
}

/// A deferred trigger makes COMMIT itself slow. A cancel comes too late then.
async fn postgres_cancel_while_edits_are_saved(request: &dbfinch::db::ConnectRequest) {
    use dbfinch::db::ParamStatement;

    let mut client = connect(request).await;
    let mut other = connect(request).await;

    for (seconds, answers) in [(2, true), (9, false)] {
        run(
            &mut client,
            &format!(
                "DROP TABLE IF EXISTS jbdb_scratch.slow; CREATE TABLE jbdb_scratch.slow (id int); \
                 CREATE OR REPLACE FUNCTION jbdb_scratch.wait() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN PERFORM pg_sleep({seconds}); RETURN NULL; END $$; \
                 CREATE CONSTRAINT TRIGGER wait AFTER INSERT ON jbdb_scratch.slow DEFERRABLE INITIALLY DEFERRED \
                 FOR EACH ROW EXECUTE FUNCTION jbdb_scratch.wait()"
            ),
        )
        .await;
        let insert = ParamStatement {
            sql: "INSERT INTO jbdb_scratch.slow VALUES (1)".into(),
            params: Vec::new(),
        };
        let outcome = client.apply(&[insert], &cancel_after(300)).await;

        if answers {
            assert_eq!(outcome.expect("saved"), [1]);
            let count = scalar(&mut other, "SELECT count(*) FROM jbdb_scratch.slow").await;
            assert_eq!(count.as_deref(), Some("1"));
        } else {
            assert!(outcome.unwrap_err().is_maybe_saved());
        }
    }
}

/// PostgreSQL waits for the table's lock while it prepares the statement.
async fn postgres_cancel_while_waiting_for_a_lock(request: &dbfinch::db::ConnectRequest) {
    let mut other = connect(request).await;
    other.begin().await.expect("begin");
    run(&mut other, "LOCK TABLE jbdb_scratch.people IN ACCESS EXCLUSIVE MODE").await;

    let mut client = connect(request).await;
    let session = scalar(&mut client, "SELECT pg_backend_pid()").await;

    for in_transaction in [false, true] {
        if in_transaction {
            client.begin().await.expect("begin");
            run(&mut client, "CREATE TEMP TABLE kept (a int)").await;
        }

        let blocked = "SELECT * FROM jbdb_scratch.people";
        let (_, outcome) = run_with(&mut client, blocked, ExecOptions::default(), &cancel_after(200)).await;
        assert!(outcome.unwrap_err().is_cancelled());
        let next = tokio::time::timeout(Duration::from_secs(3), scalar(&mut client, "SELECT pg_backend_pid()"));
        assert_eq!(next.await.expect("the next statement is not held up"), session);
        assert_eq!(client.in_transaction(), in_transaction);
    }

    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM kept").await.as_deref(),
        Some("0")
    );
    client.rollback().await.expect("rollback");
    other.rollback().await.expect("rollback");
}

async fn postgres_text_that_is_not_utf8(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    let (_, outcome) = run_with(
        &mut client,
        "SET client_encoding TO 'LATIN1'; SELECT 1 AS id, chr(233) AS letter",
        ExecOptions::default(),
        &CancellationToken::new(),
    )
    .await;
    let error = outcome.expect_err("not shown as something else");
    assert!(error.message.contains("letter"), "{}", error.message);

    let fetch = dbfinch::db::ParamStatement {
        sql: "SELECT chr(233)".into(),
        params: Vec::new(),
    };
    client.fetch_value(&fetch).await.expect_err("a cell value");
    run(&mut client, "CREATE TABLE jbdb_scratch.caf (a int)").await;
    run(
        &mut client,
        "DO $$ BEGIN EXECUTE format('ALTER TABLE jbdb_scratch.caf RENAME TO %I', 'caf' || chr(233)); END $$",
    )
    .await;
    client.list_objects("jbdb_scratch").await.expect_err("an object name");
    client.list_columns("jbdb_scratch").await.expect_err("a column's table");
    run(
        &mut client,
        "DO $$ BEGIN EXECUTE format('DROP TABLE jbdb_scratch.%I', 'caf' || chr(233)); END $$",
    )
    .await;
    run(&mut client, "SET client_encoding TO 'UTF8'").await;
    assert_eq!(scalar(&mut client, "SELECT chr(233)").await.as_deref(), Some("é"));
}

async fn postgres_many_notices(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    let noisy = |count| format!("DO $$ BEGIN FOR i IN 1..{count} LOOP RAISE NOTICE 'note %', i; END LOOP; END $$");
    let some = run(&mut client, &noisy(1_000)).await;
    assert_eq!(some.messages.len(), 1_000);
    let many = run(&mut client, &noisy(1_500)).await;
    assert_eq!(many.messages.len(), 1_001);
    assert_eq!(many.messages[1_000], "500 more messages were left out.");
    assert_eq!(run(&mut client, &noisy(1)).await.messages, ["NOTICE: note 1"]);
}

fn cancel_after(milliseconds: u64) -> CancellationToken {
    let token = CancellationToken::new();
    let canceller = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(milliseconds)).await;
        canceller.cancel();
    });
    token
}

/// COMMIT on a transaction the server already aborted rolls back: that is a
/// failure to report, not a success.
async fn postgres_failed_commit(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    client.begin().await.expect("begin");
    run(
        &mut client,
        "INSERT INTO jbdb_scratch.people (id, name) VALUES (40, 'Lost')",
    )
    .await;
    // The first error is undone on its own; the second aborts the transaction.
    for (sql, usable) in [
        ("DO $$ BEGIN RAISE EXCEPTION 'stop'; END $$", true),
        ("ROLLBACK TO SAVEPOINT missing", false),
    ] {
        let failed = run_with(&mut client, sql, ExecOptions::default(), &CancellationToken::new()).await;
        assert!(failed.1.is_err(), "{sql}");
        let next = run_with(
            &mut client,
            "SELECT 1",
            ExecOptions::default(),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(next.1.is_ok(), usable, "after {sql}");
    }

    assert!(client.in_transaction(), "the aborted transaction is still open");
    let error = client.commit().await.expect_err("nothing was committed");
    assert!(error.message.contains("rolled back"), "{}", error.message);
    assert!(!client.in_transaction());
    assert_eq!(
        scalar(&mut client, "SELECT count(*) FROM jbdb_scratch.people WHERE id = 40")
            .await
            .as_deref(),
        Some("0")
    );
    client.close().await;
}

/// "Copy as INSERT" text runs on the engine it was copied from.
async fn copied_inserts_run(dialect: &Dialect, client: &mut DbClient) {
    use dbfinch::export::{Selection, to_insert};

    let prefix = dialect.prefix;
    let (binary, flag) = match dialect.engine {
        Engine::SqlServer => ("varbinary(20)", "bit"),
        Engine::Postgres => ("bytea", "boolean"),
        Engine::MySql => ("varbinary(20)", "boolean"),
    };
    run(
        client,
        &format!("CREATE TABLE {prefix}copies (id int, note varchar(40), raw {binary}, flag {flag})"),
    )
    .await;
    let columns: Vec<_> = run(client, &format!("SELECT * FROM {prefix}copies")).await.results[0]
        .columns
        .clone();
    let flag_text = if dialect.engine == Engine::Postgres {
        "true"
    } else {
        "1"
    };
    let rows = vec![
        vec![Some("1"), Some("O'Brien \\ x"), Some("0xDEAD"), Some(flag_text)],
        vec![Some("2"), Some(""), Some("0x"), None],
    ];
    let sql = to_insert(
        &Selection {
            columns: columns.iter().collect(),
            rows: rows.clone(),
        },
        dialect.engine,
        &format!("{prefix}copies"),
    );
    run(client, &sql).await;
    let back = run(client, &format!("SELECT * FROM {prefix}copies ORDER BY id")).await;

    for (r, row) in rows.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            assert_eq!(
                back.results[0].table.get(r, c),
                *cell,
                "{:?} {r},{c}: {sql}",
                dialect.engine
            );
        }
    }
}

async fn postgres_read_only(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    run(
        &mut client,
        "CREATE FUNCTION jbdb_scratch.sneaky() RETURNS int LANGUAGE sql AS $$ INSERT INTO jbdb_scratch.people (id, name) VALUES (99, 'x') RETURNING id $$",
    )
    .await;

    let read_only = ExecOptions {
        read_only: true,
        ..Default::default()
    };

    // With the guard skipped, the server still refuses writes.
    for sql in [
        "WITH new AS (INSERT INTO jbdb_scratch.people (id, name) VALUES (98, 'x') RETURNING id) SELECT id FROM new",
        "SELECT jbdb_scratch.sneaky()",
        "SELECT 1 AS a INTO jbdb_scratch.nope",
    ] {
        let (_, outcome) = run_with(&mut client, sql, read_only, &CancellationToken::new()).await;
        let error = outcome.expect_err("server refuses");
        assert!(
            error.message.contains("read-only transaction"),
            "{sql}: {}",
            error.message
        );
    }

    // Nor can a COMMIT end the transaction that refuses them.
    for sql in [
        "COMMIT; DELETE FROM jbdb_scratch.people",
        "SET TRANSACTION READ WRITE; DELETE FROM jbdb_scratch.people",
        "INSERT INTO jbdb_scratch.people (id, name) VALUES (98, 'x')",
        "SELECT 1; ROLLBACK; DELETE FROM jbdb_scratch.people",
        "SELECT 1 >--'\n0; COMMIT; DELETE FROM jbdb_scratch.people --'",
    ] {
        let (rows, outcome) = run_with(&mut client, sql, read_only, &CancellationToken::new()).await;
        let error = outcome.expect_err("refused");
        assert!(
            error.message.contains("read-only connection"),
            "{sql}: {}",
            error.message
        );
        assert!(rows.results.is_empty());
    }

    // A capped read does not break the statements after it.
    let capped = ExecOptions {
        row_cap: 10,
        ..read_only
    };
    let (rows, outcome) = run_with(
        &mut client,
        "SELECT g FROM generate_series(1, 100000) g; SELECT 'after'",
        capped,
        &CancellationToken::new(),
    )
    .await;
    outcome.expect("capped read-only batch");
    assert_eq!(rows.results.len(), 2);
    assert_eq!(rows.cell(1, 0, 0).as_deref(), Some("after"));

    // Reads still work, and no transaction is left open.
    let (rows, outcome) = run_with(
        &mut client,
        "SELECT COUNT(*) FROM jbdb_scratch.people",
        read_only,
        &CancellationToken::new(),
    )
    .await;
    outcome.unwrap();
    assert_eq!(rows.cell(0, 0, 0).as_deref(), Some("2"));
    assert_eq!(
        scalar(
            &mut client,
            "SELECT count(*) FROM jbdb_scratch.people WHERE id IN (98, 99)"
        )
        .await
        .as_deref(),
        Some("0")
    );
    client.close().await;
}

/// The guard reads each of these as one SELECT, so nobody was asked.
async fn mysql_modes_that_hide_a_write(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    run(&mut client, "CREATE TABLE jbdb_hidden (id int)").await;
    let options = ExecOptions {
        check_modes: true,
        ..Default::default()
    };
    let single = "SELECT 'a\\'; INSERT INTO jbdb_hidden VALUES (1) #'";
    let double = "SELECT \"a\\\"; INSERT INTO jbdb_hidden VALUES (1) #\" FROM (SELECT 1 AS `a\\`) t";
    let accented = "SELECT 'é'";

    for (setting, sql, refused) in [
        ("sql_mode = 'NO_BACKSLASH_ESCAPES'", single, true),
        ("sql_mode = 'ANSI_QUOTES'", double, true),
        ("sql_mode = 'ANSI_QUOTES'", single, false),
        ("sql_mode = 'NO_BACKSLASH_ESCAPES'", "SELECT 'a'", false),
        ("sql_mode = DEFAULT", single, false),
        ("character_set_client = latin1", accented, true),
        ("character_set_client = utf8mb4", accented, false),
    ] {
        run(&mut client, &format!("SET SESSION {setting}")).await;
        let analysis = dbfinch::guard::analyze_writes(Engine::MySql, sql);
        assert!(!analysis.writes && analysis.dangers.is_empty(), "{sql}");
        let (_, outcome) = run_with(&mut client, sql, options, &CancellationToken::new()).await;

        match outcome {
            Err(error) if refused => assert!(error.is_unsure(), "{setting}: {}", error.message),
            outcome => assert!(!refused && outcome.is_ok(), "{setting}: {outcome:?}"),
        }

        let count = scalar(&mut client, "SELECT COUNT(*) FROM jbdb_hidden").await;
        assert_eq!(count.as_deref(), Some("0"), "{setting}");
    }

    run(&mut client, "DROP TABLE jbdb_hidden").await;
}

async fn mysql_read_only(request: &dbfinch::db::ConnectRequest) {
    let mut client = connect(request).await;
    // The test container logs binary changes; allow a function that writes.
    run(&mut client, "SET GLOBAL log_bin_trust_function_creators = 1").await;
    run(
        &mut client,
        "CREATE FUNCTION sneaky() RETURNS int MODIFIES SQL DATA NOT DETERMINISTIC BEGIN INSERT INTO people (id, name) VALUES (99, 'x'); RETURN 1; END",
    )
    .await;

    let read_only = ExecOptions {
        read_only: true,
        ..Default::default()
    };

    for sql in ["SELECT sneaky()", "SELECT 1; SELECT sneaky()"] {
        let (_, outcome) = run_with(&mut client, sql, read_only, &CancellationToken::new()).await;
        let error = outcome.expect_err("server refuses");
        assert!(
            error.message.contains("READ ONLY transaction"),
            "{sql}: {}",
            error.message
        );
    }

    mysql_modes_that_hide_a_write(request).await;
    mysql_long_script(request).await;
    mysql_stop_that_is_hidden(request).await;
    mysql_stop_that_fails(request).await;

    // A backslash is a letter then, so the text ends before the COMMIT.
    run(&mut client, "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'").await;

    for sql in [
        "COMMIT; DELETE FROM people",
        "SET autocommit = 1; DELETE FROM people",
        "/*!COMMIT*/; DELETE FROM people",
        "UPDATE people SET name = 'x'",
        "SELECT @#'\n; COMMIT; DELETE FROM people #'",
        "SELECT 'a\\'; COMMIT; DELETE FROM people #'",
    ] {
        let (_, outcome) = run_with(&mut client, sql, read_only, &CancellationToken::new()).await;
        let error = outcome.expect_err("refused");
        assert!(
            error.message.contains("read-only connection"),
            "{sql}: {}",
            error.message
        );
    }

    run(&mut client, "SET SESSION sql_mode = DEFAULT").await;
    let (_, outcome) = run_with(
        &mut client,
        "(SELECT 'it\\'s', 'é'); /* one */ SHOW TABLES; -- two\nTABLE people",
        read_only,
        &CancellationToken::new(),
    )
    .await;
    outcome.expect("reads run");

    let (rows, outcome) = run_with(
        &mut client,
        "SELECT COUNT(*) FROM people",
        read_only,
        &CancellationToken::new(),
    )
    .await;
    outcome.unwrap();
    assert_eq!(rows.cell(0, 0, 0).as_deref(), Some("2"));

    // BIT columns show as numbers.
    run(&mut client, "CREATE TABLE bits (a bit(1), b bit(10))").await;
    run(&mut client, "INSERT INTO bits VALUES (b'1', b'1000000001')").await;
    let bits = run(&mut client, "SELECT a, b FROM bits").await;
    assert_eq!(bits.cell(0, 0, 0).as_deref(), Some("1"));
    assert_eq!(bits.cell(0, 0, 1).as_deref(), Some("513"));
    client.close().await;
}
