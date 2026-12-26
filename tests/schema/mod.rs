//! What the tree shows of a table: indexes and foreign keys, against the live
//! servers.

mod scripts;

use std::time::{Duration, Instant};

use dbfinch::config::{AppDirs, Connection, Engine};
use dbfinch::db::{
    ConnectRequest, DbClient, DbError, ExecOptions, ForeignKey, IndexInfo, Routine, RoutineKind, ScriptOf, TableDetail,
};
use dbfinch::editsql::{EditTarget, RowEdit, apply_statements};
use dbfinch::export::key_condition;
use dbfinch::ui::App;
use tokio_util::sync::CancellationToken;

use crate::common::*;

/// Quotes of every engine, a space and a letter that is not ASCII.
const HOSTILE: &str = "pa\"r]e`n't é";

struct Dialect {
    engine: Engine,
    schema: &'static str,
    /// Another schema; in MySQL another database.
    other: &'static str,
    /// Creates `typed` with one row, whose columns have the types of keys, and
    /// adds a row with other values.
    typed: &'static [&'static str],
    /// Changes a table and keeps it locked until the session ends.
    lock: &'static [&'static str],
}

const SQL_SERVER: Dialect = Dialect {
    engine: Engine::SqlServer,
    schema: "dbo",
    other: "other ]x",
    typed: &[
        "CREATE TABLE dbo.typed (a bigint, b decimal(12,2), c nvarchar(40), d varchar(40), e uniqueidentifier, f date, g datetime, \
         h datetime2(3), i datetimeoffset, j binary(16), k varbinary(32), l bit, m money, n time, o char(5), p smalldatetime, q real)",
        "INSERT INTO dbo.typed VALUES (9007199254740993, -12.50, N'日本 O''x', 'a\\b', '6F9619FF-8B86-D011-B42D-00C04FC964FF', '2026-01-02', \
         '2026-01-02T03:04:05.123', '2026-01-02 03:04:05.12', '2026-01-02 03:04:05 -05:30', 0x00FF, \
         0x000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F, 1, 90071992547409.9301, '03:04:05.5', 'ab', '2026-01-02 03:04', 1.1)",
        "INSERT INTO dbo.typed (a, b, c, d) VALUES (9007199254740992, 12.50, N'日本', 'a')",
    ],
    lock: &["BEGIN TRANSACTION", "ALTER TABLE dbo.detail ADD more int"],
};

const POSTGRES: Dialect = Dialect {
    engine: Engine::Postgres,
    schema: "jbdb_scratch",
    other: "jbdb_scratch_2",
    typed: &[
        "CREATE TYPE jbdb_scratch.mood AS ENUM ('it''s ok', 'bad')",
        "CREATE TABLE jbdb_scratch.typed (a bigint, b numeric(12,2), c text, d varchar(40), e uuid, f date, g timestamp, h timestamptz, \
         i bytea, j boolean, k char(5), l jbdb_scratch.mood, m time, n money, o interval, p inet, q real)",
        "INSERT INTO jbdb_scratch.typed VALUES (9007199254740993, -12.50, '日本 O''x', 'a\\b', '6f9619ff-8b86-d011-b42d-00c04fc964ff', \
         '2026-01-02', '2026-01-02 03:04:05.123456', '2026-01-02 03:04:05-05:30', '\\x000102030405060708090a0b0c0d0e0f', true, 'ab', \
         'it''s ok', '03:04:05.5', 12.5, '1 day 02:00', '10.0.0.1', 1.1)",
        "INSERT INTO jbdb_scratch.typed (a, b, c, d) VALUES (9007199254740992, 12.50, '日本', 'a')",
    ],
    lock: &["BEGIN", "ALTER TABLE jbdb_scratch.detail ADD more int"],
};

const MYSQL: Dialect = Dialect {
    engine: Engine::MySql,
    schema: "jbdb_scratch",
    other: "jbdb_scratch_2",
    typed: &[
        "CREATE TABLE typed (a bigint unsigned, b decimal(12,2), c varchar(40) CHARACTER SET utf8mb4, d varchar(40), e binary(16), f date, \
         g datetime(3), h timestamp(6) NULL, i varbinary(32), j bit(4), k enum('it''s ok', 'bad'), l time(2), m char(5), n year, \
         o tinyint(1), p set('x', 'y'))",
        "INSERT INTO typed VALUES (18446744073709551615, -12.50, '日本 O''x', 'a\\\\b', UNHEX('00112233445566778899AABBCCDDEEFF'), '2026-01-02', \
         '2026-01-02 03:04:05.123', '2026-01-02 03:04:05.123456', UNHEX(REPEAT('5C', 32)), 5, 'it''s ok', '-03:04:05.5', 'ab', 2026, 1, 'x,y')",
        "INSERT INTO typed (a, b, c, d) VALUES (18446744073709551614, 12.50, '日本', 'a')",
    ],
    lock: &["LOCK TABLES detail WRITE"],
};

impl Dialect {
    fn name(&self, schema: &str, table: &str) -> String {
        format!("{}.{}", self.engine.quote_ident(schema), self.engine.quote_ident(table))
    }

    fn quote(&self, name: &str) -> String {
        self.engine.quote_ident(name)
    }
}

pub async fn sql_server(request: &ConnectRequest) {
    let mut client = connect(request).await;
    run(&mut client, "CREATE SCHEMA [other ]]x]").await;
    keys(&SQL_SERVER, &mut client).await;

    for sql in [
        "CREATE TABLE dbo.detail (id int NOT NULL CONSTRAINT detail_pk PRIMARY KEY, a int NOT NULL, b nvarchar(20) NULL, c int NULL)",
        "CREATE UNIQUE INDEX two ON dbo.detail (b DESC, a) INCLUDE (c) WHERE a > 3",
        "CREATE NONCLUSTERED COLUMNSTORE INDEX wide ON dbo.detail (a, b)",
        "CREATE INDEX off_now ON dbo.detail (c)",
        "ALTER INDEX off_now ON dbo.detail DISABLE",
        "CREATE PARTITION FUNCTION by_a (int) AS RANGE LEFT FOR VALUES (10)",
        "CREATE PARTITION SCHEME on_a AS PARTITION by_a ALL TO ([PRIMARY])",
        "CREATE TABLE dbo.parts (a int NOT NULL, b int NOT NULL) ON on_a (a)",
        "CREATE INDEX hidden ON dbo.parts (b) ON on_a (a)",
    ] {
        run(&mut client, sql).await;
    }

    let detail = client.table_detail("dbo", "detail").await.expect("detail");
    assert_eq!(
        detail.indexes,
        [
            IndexInfo {
                unique: true,
                primary_key: true,
                ..index("detail_pk", &["id"])
            },
            IndexInfo {
                unused: Some("disabled"),
                ..index("off_now", &["c"])
            },
            IndexInfo {
                included: vec!["c".into()],
                unique: true,
                filter: Some("([a]>(3))".into()),
                ..index("two", &["b DESC", "a"])
            },
            IndexInfo {
                method: Some("columnstore".into()),
                ..index("wide", &["a", "b"])
            },
        ]
    );
    // The column of the partitions is in the index, but nobody asked for it.
    let parts = client.table_detail("dbo", "parts").await.expect("parts");
    assert_eq!(parts.indexes, [index("hidden", &["b"])]);

    shared(&SQL_SERVER, request, &mut client).await;
    sql_server_definitions(&mut client).await;
    scripts::sql_server(request).await;
}

pub async fn postgres(request: &ConnectRequest) {
    let mut client = connect(request).await;
    run(&mut client, "DROP SCHEMA IF EXISTS jbdb_scratch_2 CASCADE").await;
    run(&mut client, "CREATE SCHEMA jbdb_scratch_2").await;
    keys(&POSTGRES, &mut client).await;

    for sql in [
        "CREATE TABLE jbdb_scratch.detail (id int CONSTRAINT detail_pk PRIMARY KEY, a int, b text, c int, \"d e\" text[])",
        "CREATE UNIQUE INDEX two ON jbdb_scratch.detail (lower(b), a DESC) INCLUDE (c) WHERE a > 3",
        "CREATE INDEX words ON jbdb_scratch.detail USING gin (\"d e\")",
        "CREATE MATERIALIZED VIEW jbdb_scratch.stored AS SELECT a FROM jbdb_scratch.detail",
        "CREATE INDEX stored_a ON jbdb_scratch.stored (a)",
        // Each partition of `parts` adds a row for the key that refers to it.
        "CREATE TABLE jbdb_scratch.parts (id int, r int, PRIMARY KEY (id, r)) PARTITION BY RANGE (r)",
        "CREATE TABLE jbdb_scratch.parts_1 PARTITION OF jbdb_scratch.parts FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE jbdb_scratch.parts_2 PARTITION OF jbdb_scratch.parts FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE jbdb_scratch.to_parts (a int, b int, CONSTRAINT once FOREIGN KEY (a, b) REFERENCES jbdb_scratch.parts (id, r)) \
         PARTITION BY RANGE (a)",
        "CREATE TABLE jbdb_scratch.to_parts_1 PARTITION OF jbdb_scratch.to_parts FOR VALUES FROM (0) TO (10)",
    ] {
        run(&mut client, sql).await;
    }

    let detail = client.table_detail("jbdb_scratch", "detail").await.expect("detail");
    assert_eq!(
        detail.indexes,
        [
            IndexInfo {
                unique: true,
                primary_key: true,
                ..index("detail_pk", &["id"])
            },
            IndexInfo {
                included: vec!["c".into()],
                unique: true,
                filter: Some("(a > 3)".into()),
                ..index("two", &["lower(b)", "a DESC"])
            },
            IndexInfo {
                method: Some("gin".into()),
                ..index("words", &["d e"])
            },
        ]
    );
    let stored = client.table_detail("jbdb_scratch", "stored").await.expect("stored");
    assert_eq!(stored.indexes, [index("stored_a", &["a"])]);

    for table in ["to_parts", "to_parts_1"] {
        let detail = client.table_detail("jbdb_scratch", table).await.expect("parts");
        let once = ForeignKey {
            name: "once".into(),
            columns: vec!["a".into(), "b".into()],
            ref_schema: "jbdb_scratch".into(),
            ref_table: "parts".into(),
            ref_columns: vec!["id".into(), "r".into()],
            ..Default::default()
        };
        assert_eq!(detail.foreign_keys, [once], "{table}");
    }

    let version = run(
        &mut client,
        "SELECT current_setting('server_version_num')::int >= 180000",
    )
    .await;

    if version.cell(0, 0, 0).as_deref() == Some("true") {
        for sql in [
            "CREATE TABLE jbdb_scratch.rooms (id int4range, valid daterange, PRIMARY KEY (id, valid WITHOUT OVERLAPS))",
            "CREATE TABLE jbdb_scratch.stays (room int4range, during daterange, \
             FOREIGN KEY (room, PERIOD during) REFERENCES jbdb_scratch.rooms (id, PERIOD valid))",
        ] {
            run(&mut client, sql).await;
        }

        let stays = client.table_detail("jbdb_scratch", "stays").await.expect("stays");
        assert!(stays.foreign_keys[0].period);
        eprintln!("Postgres: a key with a period was read");
    }

    // Building this index fails at the end, and the server keeps what is left.
    run(
        &mut client,
        "CREATE TABLE jbdb_scratch.twice AS SELECT 1 AS a FROM generate_series(1, 2)",
    )
    .await;
    let failing = "CREATE UNIQUE INDEX CONCURRENTLY broken ON jbdb_scratch.twice (a)";
    let (_, failed) = run_with(&mut client, failing, ExecOptions::default(), &CancellationToken::new()).await;
    assert!(failed.is_err());
    let twice = client.table_detail("jbdb_scratch", "twice").await.expect("twice");
    let broken = IndexInfo {
        unique: true,
        unused: Some("invalid"),
        ..index("broken", &["a"])
    };
    assert_eq!(twice.indexes, [broken]);

    // The transaction around the queries leaves nothing behind.
    run(&mut client, "SET search_path TO jbdb_scratch_2, public").await;

    for table in ["detail", "no such table"] {
        let _ = client.table_detail("jbdb_scratch", table).await;
        let path = scalar(&mut client, "SHOW search_path").await;
        assert_eq!(path.as_deref(), Some("jbdb_scratch_2, public"));
        assert_eq!(scalar(&mut client, "SHOW lock_timeout").await.as_deref(), Some("0"));
        let outside = "SELECT now() = statement_timestamp()";
        assert_eq!(scalar(&mut client, outside).await.as_deref(), Some("true"));
    }

    run(&mut client, "RESET search_path").await;
    client.begin().await.unwrap();
    run(&mut client, "INSERT INTO jbdb_scratch.detail (id) VALUES (1)").await;
    let error = client.table_detail("jbdb_scratch", "detail").await.unwrap_err();
    assert!(error.message.contains("open transaction"), "{}", error.message);
    client.commit().await.unwrap();
    let kept = scalar(&mut client, "SELECT count(*) FROM jbdb_scratch.detail").await;
    assert_eq!(kept.as_deref(), Some("1"));

    shared(&POSTGRES, request, &mut client).await;
    postgres_definitions(&mut client).await;
    scripts::postgres(request).await;
    run(&mut client, "DROP SCHEMA jbdb_scratch_2 CASCADE").await;
}

pub async fn mysql(request: &ConnectRequest) {
    let mut client = connect(request).await;
    run(&mut client, "DROP DATABASE IF EXISTS jbdb_scratch_2").await;
    run(&mut client, "CREATE DATABASE jbdb_scratch_2").await;
    keys(&MYSQL, &mut client).await;

    for sql in [
        "CREATE TABLE detail (id int PRIMARY KEY, a int, b varchar(20), c text, UNIQUE KEY two (b DESC, a), KEY start (c(10)), \
         KEY expression ((lower(b))), KEY unseen (a) INVISIBLE, FULLTEXT KEY words (c))",
        "CREATE VIEW detail_view AS SELECT a FROM detail",
    ] {
        run(&mut client, sql).await;
    }

    let detail = client.table_detail("jbdb_scratch", "detail").await.expect("detail");
    assert_eq!(
        detail.indexes,
        [
            IndexInfo {
                unique: true,
                primary_key: true,
                ..index("PRIMARY", &["id"])
            },
            index("expression", &["lower(`b`)"]),
            index("start", &["c(10)"]),
            IndexInfo {
                unique: true,
                ..index("two", &["b DESC", "a"])
            },
            IndexInfo {
                unused: Some("invisible"),
                ..index("unseen", &["a"])
            },
            IndexInfo {
                method: Some("FULLTEXT".into()),
                ..index("words", &["c"])
            },
        ]
    );

    // A tab of a view asks too.
    let view = client.table_detail("jbdb_scratch", "detail_view").await;
    assert_eq!(view.expect("view"), TableDetail::default());
    shared(&MYSQL, request, &mut client).await;
    mysql_definitions(request, &mut client).await;
    a_jump_to_another_database_stays_there(request, &mut client).await;
    // Tables of the other scratch database refer to it.
    run(&mut client, "SET foreign_key_checks = 0").await;
    run(&mut client, "DROP DATABASE jbdb_scratch_2").await;
}

fn index(name: &str, columns: &[&str]) -> IndexInfo {
    IndexInfo {
        name: name.into(),
        columns: columns.iter().map(|c| (*c).to_owned()).collect(),
        ..Default::default()
    }
}

/// Foreign keys, which all engines write the same way.
async fn keys(dialect: &Dialect, client: &mut DbClient) {
    let parent = dialect.name(dialect.other, HOSTILE);
    let child = dialect.name(dialect.schema, "child ]é");
    let odd = dialect.quote("b `\"]c");

    for sql in [
        format!("CREATE TABLE {parent} (a int NOT NULL, {odd} int NOT NULL, c int NOT NULL, PRIMARY KEY (a, {odd}))"),
        // The columns come in another order than in the table.
        format!(
            "CREATE TABLE {child} (id int NOT NULL PRIMARY KEY, x int, y int, up int, \
             CONSTRAINT away FOREIGN KEY (y, x) REFERENCES {parent} (a, {odd}) ON DELETE CASCADE ON UPDATE CASCADE, \
             CONSTRAINT self FOREIGN KEY (up) REFERENCES {child} (id))"
        ),
    ] {
        run(client, &sql).await;
    }

    let detail = client
        .table_detail(dialect.schema, "child ]é")
        .await
        .expect("foreign keys");
    assert_eq!(
        detail.foreign_keys,
        [
            ForeignKey {
                name: "away".into(),
                columns: vec!["y".into(), "x".into()],
                ref_schema: dialect.other.into(),
                ref_table: HOSTILE.into(),
                ref_columns: vec!["a".into(), "b `\"]c".into()],
                on_delete: Some("cascade".into()),
                on_update: Some("cascade".into()),
                period: false,
            },
            ForeignKey {
                name: "self".into(),
                columns: vec!["up".into()],
                ref_schema: dialect.schema.into(),
                ref_table: "child ]é".into(),
                ref_columns: vec!["id".into()],
                ..Default::default()
            },
        ],
        "{:?}",
        dialect.engine
    );

    // Each rule that the engine has.
    let mut rules = vec!["SET NULL"];

    if dialect.engine != Engine::MySql {
        rules.push("SET DEFAULT");
    }

    if dialect.engine != Engine::SqlServer {
        rules.push("RESTRICT");
    }

    for (number, rule) in rules.into_iter().enumerate() {
        let name = format!("rule_{number}");
        let table = dialect.name(dialect.schema, &name);
        let sql = format!(
            "CREATE TABLE {table} (id int NOT NULL PRIMARY KEY, x int, \
             CONSTRAINT {name}_fk FOREIGN KEY (x) REFERENCES {child} (id) ON DELETE {rule})"
        );
        run(client, &sql).await;
        let detail = client.table_detail(dialect.schema, &name).await.expect("rule");
        let key = &detail.foreign_keys[0];
        assert_eq!(key.on_delete, Some(rule.to_lowercase()), "{:?}", dialect.engine);
        assert_eq!(key.on_update, None, "{:?}", dialect.engine);
    }
}

async fn shared(dialect: &Dialect, request: &ConnectRequest, client: &mut DbClient) {
    let engine = dialect.engine;
    let plain = dialect.name(dialect.schema, "plain");
    run(client, &format!("CREATE TABLE {plain} (a int)")).await;
    let detail = client.table_detail(dialect.schema, "plain").await;
    assert_eq!(detail, Ok(TableDetail::default()), "{engine:?}");

    for (schema, table) in [(dialect.schema, "it's gone"), ("no such schema", "plain")] {
        let error = client.table_detail(schema, table).await.unwrap_err();
        assert!(
            error.message.starts_with("The table no longer exists."),
            "{engine:?}: {}",
            error.message
        );
        assert!(!error.lost);
    }

    found_by_its_key(dialect, client).await;
    read_only(dialect, client).await;
    locked(dialect, request, client).await;
}

/// The condition of a jump finds the row again from what the grid shows.
async fn found_by_its_key(dialect: &Dialect, client: &mut DbClient) {
    for sql in dialect.typed {
        run(client, sql).await;
    }

    let table = dialect.name(dialect.schema, "typed");
    let shown = run(client, &format!("SELECT * FROM {table} WHERE f IS NOT NULL")).await;
    let result = &shown.results[0];
    assert_eq!(result.table.row_count(), 1);
    let cells: Vec<_> = result
        .columns
        .iter()
        .enumerate()
        .map(|(i, column)| (column.name.as_str(), column.kind, result.table.get(0, i)))
        .collect();
    let mut failed = Vec::new();

    if dialect.engine == Engine::SqlServer {
        // This login reads 2026-01-02 as the first of February.
        run(client, "SET LANGUAGE British").await;
    }

    // Each type alone, and all pairs of neighbours as keys of two columns.
    for key in cells.chunks(1).chain(cells.windows(2)) {
        let condition = key_condition(dialect.engine, key).unwrap_or_else(|| panic!("no condition for {key:?}"));
        let sql = format!("SELECT count(*) FROM {table} WHERE {condition}");
        let (counted, outcome) = run_with(client, &sql, ExecOptions::default(), &CancellationToken::new()).await;
        let count = outcome.map(|()| counted.cell(0, 0, 0));

        if count.as_ref().ok().and_then(Option::as_deref) != Some("1") {
            failed.push(format!("{condition}: {count:?}"));
        }
    }

    assert!(failed.is_empty(), "{:?}\n{}", dialect.engine, failed.join("\n"));

    if dialect.engine == Engine::SqlServer {
        dates_of_a_british_login(client).await;
        run(client, "SET LANGUAGE us_english").await;
    }
}

async fn dates_of_a_british_login(client: &mut DbClient) {
    run(
        client,
        "CREATE TABLE dbo.dated (d datetime PRIMARY KEY, s smalldatetime, t datetime2)",
    )
    .await;
    let target = EditTarget {
        engine: Engine::SqlServer,
        schema: "dbo".into(),
        table: "dated".into(),
        key_columns: vec!["d".into()],
        column_types: [("d", "datetime"), ("s", "smalldatetime"), ("t", "datetime2")]
            .map(|(name, ty)| (name.into(), ty.into()))
            .to_vec(),
    };
    let value = |column: &str, value: &str| (column.to_owned(), Some(value.to_owned()));
    let edits = [
        RowEdit::Insert {
            values: vec![value("d", "2026-01-02 03:04:05.12"), value("s", "2026-01-02 03:04")],
        },
        RowEdit::Update {
            key: vec![Some("2026-01-02 03:04:05.12".into())],
            changes: vec![value("s", "2026-03-04"), value("t", "2026-05-06 07:08")],
        },
    ];

    for edit in &edits {
        let counts = client
            .apply(
                &apply_statements(&target, std::slice::from_ref(edit)),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;
        assert_eq!(counts.expect("edit"), [1]);
    }

    let row = run(client, "SELECT * FROM dbo.dated").await;
    let row: Vec<_> = (0..3).map(|column| row.cell(0, 0, column).unwrap()).collect();
    assert_eq!(
        row,
        ["2026-01-02 03:04:05.12", "2026-03-04 00:00:00", "2026-05-06 07:08:00"]
    );
}

/// The queries work where the server itself refuses writes.
async fn read_only(dialect: &Dialect, client: &mut DbClient) {
    let set = match dialect.engine {
        Engine::SqlServer => return,
        Engine::Postgres => [
            "SET default_transaction_read_only = on",
            "RESET default_transaction_read_only",
        ],
        Engine::MySql => [
            "SET SESSION TRANSACTION READ ONLY",
            "SET SESSION TRANSACTION READ WRITE",
        ],
    };
    run(client, set[0]).await;
    let detail = client.table_detail(dialect.schema, "detail").await.expect("read-only");
    assert!(!detail.indexes.is_empty());
    run(client, set[1]).await;
}

/// An open ALTER in a tab must not hold up the tree for long.
async fn locked(dialect: &Dialect, request: &ConnectRequest, client: &mut DbClient) {
    let mut other = connect(request).await;
    let table = ScriptOf::Table("detail".into());
    let whole = client.create_script(dialect.schema, &table).await.expect("a script");

    for sql in dialect.lock {
        run(&mut other, sql).await;
    }

    let started = Instant::now();
    let answer = tokio::time::timeout(Duration::from_secs(8), client.table_detail(dialect.schema, "detail"))
        .await
        .unwrap_or_else(|_| panic!("{:?}: the tree waits for the lock", dialect.engine));
    let waited = started.elapsed();
    eprintln!(
        "{:?}: a locked table answered after {} ms: {}",
        dialect.engine,
        waited.as_millis(),
        answer.as_ref().map_or_else(|e| e.message.clone(), |_| "read".into())
    );

    // A script is refused or whole.
    let script = tokio::time::timeout(Duration::from_secs(8), client.create_script(dialect.schema, &table))
        .await
        .unwrap_or_else(|_| panic!("{:?}: the script waits for the lock", dialect.engine));

    match script {
        Ok(script) => assert_eq!(script, whole),
        Err(e) => assert!(!e.lost && e.message.starts_with("Another session"), "{}", e.message),
    }

    if let Err(DbError { message, lost, .. }) = answer {
        assert!(
            message.starts_with("Another session is changing this or another table."),
            "{message}"
        );
        assert!(!lost);
    }

    // The same client goes on.
    client
        .table_detail(dialect.schema, "plain")
        .await
        .expect("another table");
    other.close().await;
    let (_, after) = run_with(
        client,
        &format!("SELECT * FROM {}", dialect.name(dialect.schema, "detail")),
        ExecOptions::default(),
        &CancellationToken::new(),
    )
    .await;
    after.expect("the lock is gone");
    client
        .table_detail(dialect.schema, "detail")
        .await
        .expect("detail again");
}

/// Works on what the worker answered until something is true.
async fn until(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
    let started = Instant::now();

    while !done(app) {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "waited too long for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
        app.handle_events();
    }
}

async fn until_ready(app: &mut App, what: &str) {
    until(app, what, |app| {
        app.active_tab().is_some_and(|tab| {
            assert!(tab.error.is_none(), "{:?}", tab.error);
            !tab.is_running() && tab.edit.is_some()
        })
    })
    .await;
}

/// MySQL queries name a table without its database. Two databases have a table
/// of the same name here, so a mistake would read or change the wrong one.
async fn a_jump_to_another_database_stays_there(request: &ConnectRequest, client: &mut DbClient) {
    for sql in [
        "CREATE TABLE jbdb_scratch_2.same (id int PRIMARY KEY, place varchar(20), note longtext, ref int)",
        "INSERT INTO jbdb_scratch_2.same VALUES (1, 'second', CONCAT('second ', REPEAT('é', 5000)), NULL), (2, 'second', 'x', NULL)",
        "CREATE TABLE same (id int PRIMARY KEY, place varchar(20), note longtext, ref int, \
         CONSTRAINT to_second FOREIGN KEY (ref) REFERENCES jbdb_scratch_2.same (id))",
        "INSERT INTO same VALUES (1, 'first', CONCAT('first ', REPEAT('é', 5000)), 2), (2, 'first', 'x', 1)",
        // Without a password, so nothing has to go into the Windows vault.
        "DROP USER IF EXISTS jbdb_scratch",
        "CREATE USER jbdb_scratch IDENTIFIED BY ''",
        "GRANT ALL ON jbdb_scratch.* TO jbdb_scratch",
        "GRANT ALL ON jbdb_scratch_2.* TO jbdb_scratch",
    ] {
        run(client, sql).await;
    }

    let folder = std::env::temp_dir().join(format!("dbfinch-jump-{}", std::process::id()));
    std::fs::create_dir(&folder).unwrap();
    let dirs = AppDirs {
        root: folder.join("config"),
    };
    let mut app = App::new(&egui::Context::default(), dirs);
    let connection = Connection {
        user: "jbdb_scratch".into(),
        database: "jbdb_scratch".into(),
        read_only: false,
        ..request.connection.clone()
    };
    let id = connection.id.clone();
    app.connections = vec![connection];
    app.select_connection(&id);
    app.open_table("jbdb_scratch", "same");
    until_ready(&mut app, "the first table").await;
    let keys = |app: &App| app.cache().unwrap().foreign_keys_of("jbdb_scratch", "same").to_vec();
    until(&mut app, "its foreign key", |app| !keys(app).is_empty()).await;

    let key = keys(&app).remove(0);
    let start = app.active_tab().unwrap();
    let start_id = start.id;
    let value = start.results[0].table.get(1, 3);
    let kind = start.results[0].table.columns[3].kind;
    let condition = key_condition(Engine::MySql, &[(key.ref_columns[0].as_str(), kind, value)]).unwrap();
    app.open_table_where(start_id, &key.ref_schema, &key.ref_table, condition);
    until_ready(&mut app, "the second table").await;

    let cell = |app: &App, col| {
        app.active_tab().unwrap().results[0]
            .table
            .get(0, col)
            .map(str::to_owned)
    };
    assert_eq!(app.active_tab().unwrap().results[0].table.row_count(), 1);
    assert_eq!(cell(&app, 1).as_deref(), Some("second"));

    // The whole value of a long cell.
    let tab = app.active_tab().unwrap().id;
    app.request_full_value(tab, 0, 2);
    until(&mut app, "the full value", |app| {
        app.active_tab().unwrap().full_value.is_some()
    })
    .await;
    let full = app.active_tab().unwrap().full_value.clone().unwrap().2;
    assert!(full.starts_with("second é") && full.chars().count() == 5007);

    // Order and filter run the query again.
    let index = app.active;
    app.change_table_view(index, |view| view.sort = Some(("place".into(), true)));
    until_ready(&mut app, "the order").await;
    app.change_table_view(index, |view| view.filters.push("`place` <> 'first'".into()));
    until_ready(&mut app, "the filter").await;
    assert_eq!(cell(&app, 1).as_deref(), Some("second"));

    let target = folder.join("rows.csv");
    app.export_all_rows(tab, target.clone());
    until(&mut app, "the export", |app| {
        app.active_tab().unwrap().exported.is_some()
    })
    .await;
    let saved = std::fs::read_to_string(&target).unwrap();
    assert!(saved.contains("\r\n1,second,second é"), "{}", &saved[..80]);

    // An edit, and the rows after it.
    let shown = app.active_tab_mut().unwrap();
    let edit = shown.edit.as_mut().unwrap();
    edit.set(&shown.results[0].table, 0, 1, Some("changed".into()));
    let shown = app.active_tab().unwrap();
    let edit = shown.edit.as_ref().unwrap();
    let edits = edit.row_edits(&shown.results[0].table);
    let statements = dbfinch::editsql::apply_statements(&edit.target, &edits);
    app.apply_edits(tab, statements);
    until(&mut app, "the edit", |app| {
        let tab = app.active_tab().unwrap();
        assert!(tab.error.is_none(), "{:?}", tab.error);
        !tab.is_running() && cell(app, 1).as_deref() == Some("changed")
    })
    .await;

    let places = async |client: &mut DbClient, database: &str| {
        let sql = format!("SELECT GROUP_CONCAT(place ORDER BY id) FROM {database}.same");
        scalar(client, &sql).await.unwrap()
    };
    assert_eq!(places(client, "jbdb_scratch").await, "first,first");
    assert_eq!(places(client, "jbdb_scratch_2").await, "changed,second");

    drop(app);
    std::fs::remove_dir_all(&folder).unwrap();
    run(client, "DROP USER jbdb_scratch").await;
}

/// Name, arguments and kind of each routine in a schema.
async fn listed(client: &mut DbClient, schema: &str) -> Vec<(String, String, RoutineKind)> {
    let routines = client.list_routines(schema).await.expect("routines");
    routines.into_iter().map(|r| (r.name, r.arguments, r.kind)).collect()
}

async fn routine(client: &mut DbClient, schema: &str, name: &str, arguments: &str) -> ScriptOf {
    let routines = client.list_routines(schema).await.expect("routines");
    let found = routines
        .into_iter()
        .find(|r| r.name == name && r.arguments == arguments);
    ScriptOf::Routine(found.unwrap_or_else(|| panic!("no routine {name}({arguments})")))
}

/// Reads a script, drops the object, runs the script and reads it again.
async fn round_trip(client: &mut DbClient, schema: &str, object: &ScriptOf, drop: &str) -> String {
    let script = client.create_script(schema, object).await;
    let script = script.unwrap_or_else(|e| panic!("{object:?}: {}", e.message));
    run(client, drop).await;
    let gone = client.create_script(schema, object).await.unwrap_err();
    assert!(
        gone.message.contains("no longer exists"),
        "{object:?}: {}",
        gone.message
    );
    run(client, &script).await;

    // The new function has another number.
    let object = match object {
        ScriptOf::Routine(r) => routine(client, schema, &r.name, &r.arguments).await,
        other => other.clone(),
    };
    assert_eq!(client.create_script(schema, &object).await.as_ref(), Ok(&script));
    script
}

fn view(name: &str) -> ScriptOf {
    ScriptOf::View(name.into())
}

async fn refused(client: &mut DbClient, schema: &str, object: &ScriptOf, reason: &str) {
    let error = client.create_script(schema, object).await.unwrap_err();
    assert!(error.message.contains(reason), "{object:?}: {}", error.message);
    assert!(!error.lost);
}

async fn sql_server_definitions(client: &mut DbClient) {
    use RoutineKind::{Function, Procedure};

    for sql in [
        "CREATE SCHEMA only_code",
        "CREATE PROCEDURE only_code.[p ]]é] @x int, @y nvarchar(20) = N'日本' OUTPUT, @z decimal(10,2) AS\nBEGIN\n  SELECT 1;\n  SELECT N'日本; é';\nEND",
        "CREATE PROCEDURE only_code.bare AS SELECT 1",
        "CREATE FUNCTION only_code.f(@x int) RETURNS int AS BEGIN RETURN @x + 1 END",
        "CREATE FUNCTION only_code.t(@x int) RETURNS table AS RETURN SELECT @x AS x",
        "CREATE PROCEDURE only_code.secret WITH ENCRYPTION AS SELECT 1",
        "/* a view */ CREATE VIEW dbo.[v ]]é] AS SELECT id, b FROM dbo.detail",
        "SET ANSI_NULLS OFF",
        "CREATE VIEW dbo.old_nulls AS SELECT 1 AS a",
        "SET ANSI_NULLS ON",
        "CREATE USER reader WITHOUT LOGIN",
        "GRANT SELECT ON dbo.old_nulls TO reader",
    ] {
        run(client, sql).await;
    }

    let schemas = client.list_schemas().await.unwrap();
    assert!(schemas.iter().any(|s| s == "only_code"), "{schemas:?}");
    assert_eq!(
        listed(client, "only_code").await,
        [
            ("bare".into(), String::new(), Procedure),
            ("f".into(), "@x int".into(), Function),
            (
                "p ]é".into(),
                "@x int, @y nvarchar(20) output, @z decimal(10,2)".into(),
                Procedure
            ),
            ("secret".into(), String::new(), Procedure),
            ("t".into(), "@x int".into(), Function),
        ]
    );

    let p = routine(
        client,
        "only_code",
        "p ]é",
        "@x int, @y nvarchar(20) output, @z decimal(10,2)",
    )
    .await;
    let script = round_trip(client, "only_code", &p, "DROP PROCEDURE only_code.[p ]]é]").await;
    assert!(script.starts_with("CREATE PROCEDURE") && script.contains("N'日本; é'"));
    let f = routine(client, "only_code", "f", "@x int").await;
    round_trip(client, "only_code", &f, "DROP FUNCTION only_code.f").await;
    let script = round_trip(client, "dbo", &view("v ]é"), "DROP VIEW dbo.[v ]]é]").await;
    assert!(script.starts_with("/* a view */ CREATE VIEW"));

    let secret = routine(client, "only_code", "secret", "").await;
    refused(
        client,
        "only_code",
        &secret,
        "is encrypted, or your user may not read it",
    )
    .await;

    let nulls = client.create_script("dbo", &view("old_nulls")).await.unwrap();
    assert!(nulls.starts_with("-- Made with SET ANSI_NULLS OFF."), "{nulls}");

    for sql in [
        "SET QUOTED_IDENTIFIER OFF",
        "CREATE VIEW dbo.old_quotes AS SELECT 1 AS a",
        "SET QUOTED_IDENTIFIER ON",
        "CREATE VIEW dbo.indexed WITH SCHEMABINDING AS SELECT id, a FROM dbo.detail",
        "CREATE UNIQUE CLUSTERED INDEX [i é] ON dbo.indexed (id)",
        "CREATE TRIGGER dbo.[t\r\nDROP TABLE x] ON dbo.indexed INSTEAD OF DELETE AS SELECT 1",
        "GRANT SELECT ON dbo.indexed TO reader",
    ] {
        run(client, sql).await;
    }

    let quotes = client.create_script("dbo", &view("old_quotes")).await.unwrap();
    assert!(
        quotes.starts_with("-- Made with SET QUOTED_IDENTIFIER OFF."),
        "{quotes}"
    );
    let indexed = client.create_script("dbo", &view("indexed")).await.unwrap();
    assert!(
        indexed.starts_with("-- Not in this script: trigger t  DROP TABLE x, index i é, permissions\nCREATE VIEW"),
        "{indexed}"
    );
    run(client, "DROP VIEW dbo.indexed").await;

    // The server keeps the old text.
    run(client, "EXEC sp_rename 'dbo.old_nulls', 'new name'").await;
    let renamed = client.create_script("dbo", &view("new name")).await.unwrap();
    assert!(
        renamed.starts_with("-- Renamed or moved: this text still has the old name.\n"),
        "{renamed}"
    );
    run(client, "ALTER SCHEMA only_code TRANSFER dbo.[v ]]é]").await;
    let moved = client.create_script("only_code", &view("v ]é")).await.unwrap();
    assert!(moved.starts_with("-- Renamed or moved"), "{moved}");

    // A user who may select from the view, and no more.
    run(client, "EXECUTE AS USER = 'reader'").await;
    refused(client, "dbo", &view("new name"), "your user may not read it").await;
    run(client, "REVERT").await;
}

async fn postgres_definitions(client: &mut DbClient) {
    use RoutineKind::{Function, Procedure};

    let version = run(client, "SELECT current_setting('server_version_num')::int >= 140000").await;
    let atomic = if version.cell(0, 0, 0).as_deref() == Some("true") {
        "CREATE FUNCTION jbdb_scratch_3.atomic() RETURNS bigint BEGIN ATOMIC SELECT CASE WHEN true THEN 1 END; SELECT count(*) FROM jbdb_scratch.detail; END"
    } else {
        "CREATE FUNCTION jbdb_scratch_3.atomic() RETURNS bigint LANGUAGE sql AS $$ SELECT count(*) FROM jbdb_scratch.detail $$"
    };

    for sql in [
        "DROP SCHEMA IF EXISTS jbdb_scratch_3 CASCADE",
        "CREATE SCHEMA jbdb_scratch_3",
        "CREATE FUNCTION jbdb_scratch_3.\"f é\"(x int) RETURNS int LANGUAGE sql AS $$ SELECT x; SELECT x + 1; $$",
        "CREATE FUNCTION jbdb_scratch_3.\"f é\"(x text, y int DEFAULT 3) RETURNS text LANGUAGE plpgsql AS $$ BEGIN RETURN x; END $$",
        "CREATE PROCEDURE jbdb_scratch_3.p(INOUT x int) LANGUAGE plpgsql AS $$ BEGIN x := 1; END $$",
        atomic,
        "CREATE AGGREGATE jbdb_scratch_3.agg(int) (SFUNC = int4pl, STYPE = int)",
        "CREATE VIEW jbdb_scratch_3.\"v \"\"é\" WITH (security_barrier, check_option = local) AS SELECT id, b AS \"b c\" FROM jbdb_scratch.detail WHERE a > 1",
        "CREATE MATERIALIZED VIEW jbdb_scratch_3.m WITH (fillfactor = 70) AS SELECT id, a FROM jbdb_scratch.detail WITH NO DATA",
        "CREATE UNIQUE INDEX m_id ON jbdb_scratch_3.m (id DESC)",
        "CREATE MATERIALIZED VIEW jbdb_scratch_3.filled AS SELECT 1 AS a",
    ] {
        run(client, sql).await;
    }

    assert_eq!(
        listed(client, "jbdb_scratch_3").await,
        [
            ("atomic".into(), String::new(), Function),
            ("f é".into(), "x integer".into(), Function),
            ("f é".into(), "x text, y integer".into(), Function),
            ("p".into(), "INOUT x integer".into(), Procedure),
        ]
    );

    let schema = "jbdb_scratch_3";
    // The names must not depend on this.
    run(client, "SET search_path TO jbdb_scratch, jbdb_scratch_3").await;
    let atomic = routine(client, schema, "atomic", "").await;
    let script = round_trip(client, schema, &atomic, "DROP FUNCTION jbdb_scratch_3.atomic").await;
    assert!(script.contains("jbdb_scratch.detail"), "the schema is named: {script}");
    let second = routine(client, schema, "f é", "x text, y integer").await;
    let script = round_trip(
        client,
        schema,
        &second,
        "DROP FUNCTION jbdb_scratch_3.\"f é\"(text, int)",
    )
    .await;
    assert!(script.contains("y integer DEFAULT 3"), "{script}");
    let p = routine(client, schema, "p", "INOUT x integer").await;
    round_trip(client, schema, &p, "DROP PROCEDURE jbdb_scratch_3.p").await;

    let script = round_trip(client, schema, &view("v \"é"), "DROP VIEW jbdb_scratch_3.\"v \"\"é\"").await;
    assert!(
        script.contains("security_barrier='true', check_option='local'"),
        "{script}"
    );
    let script = round_trip(client, schema, &view("m"), "DROP MATERIALIZED VIEW jbdb_scratch_3.m").await;
    assert!(
        script.contains("WITH NO DATA;") && script.contains("CREATE UNIQUE INDEX m_id"),
        "{script}"
    );
    let script = round_trip(
        client,
        schema,
        &view("filled"),
        "DROP MATERIALIZED VIEW jbdb_scratch_3.filled",
    )
    .await;
    assert!(!script.contains("NO DATA"));

    for sql in [
        "CREATE FUNCTION nothing() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END'",
        "CREATE VIEW jbdb_scratch_3.busy AS SELECT id FROM detail",
        "CREATE TRIGGER \"t\nDROP\" INSTEAD OF DELETE ON busy FOR EACH ROW EXECUTE FUNCTION nothing()",
        "CREATE RULE r AS ON INSERT TO busy DO INSTEAD NOTHING",
        "ALTER VIEW busy ALTER COLUMN id SET DEFAULT 5",
        "COMMENT ON COLUMN busy.id IS 'x'",
        "GRANT SELECT (id) ON busy TO PUBLIC",
        "COMMENT ON FUNCTION jbdb_scratch_3.atomic() IS 'x'",
    ] {
        run(client, sql).await;
    }

    let busy = client.create_script(schema, &view("busy")).await.unwrap();
    assert!(
        busy.starts_with(
            "-- Not in this script: trigger t DROP, rule r, column defaults, comments, permissions\nCREATE OR REPLACE VIEW"
        ),
        "{busy}"
    );
    let atomic = routine(client, schema, "atomic", "").await;
    let script = client.create_script(schema, &atomic).await.unwrap();
    assert!(
        script.starts_with("-- Not in this script: the comment\nCREATE"),
        "{script}"
    );
    run(client, "RESET search_path").await;
    run(client, "DROP SCHEMA jbdb_scratch_3 CASCADE").await;
}

async fn mysql_definitions(request: &ConnectRequest, client: &mut DbClient) {
    use RoutineKind::{Function, Procedure};

    for sql in [
        "CREATE PROCEDURE `p ``é`(IN x int, OUT y varchar(20)) BEGIN SET y = '日本; é'; SELECT x; END",
        "CREATE PROCEDURE twin() SELECT 1",
        "CREATE FUNCTION twin(a decimal(10,2)) RETURNS int DETERMINISTIC RETURN a + 1",
        "CREATE VIEW `v ``é` AS SELECT id, b FROM detail",
        "CREATE TABLE `t ``é` (id int AUTO_INCREMENT PRIMARY KEY, a varchar(20) DEFAULT 'it''s; é', FULLTEXT KEY (a)) COMMENT 'x'",
    ] {
        run(client, sql).await;
    }

    let schema = "jbdb_scratch";
    // The export tests leave functions in this database.
    let mut own = listed(client, schema).await;
    own.retain(|(name, ..)| ["p `é", "twin"].contains(&name.as_str()));
    assert_eq!(
        own,
        [
            ("p `é".into(), "IN x int, OUT y varchar(20)".into(), Procedure),
            ("twin".into(), String::new(), Procedure),
            ("twin".into(), "a decimal(10,2)".into(), Function),
        ]
    );
    let p = routine(client, schema, "p `é", "IN x int, OUT y varchar(20)").await;
    let script = round_trip(client, schema, &p, "DROP PROCEDURE `p ``é`").await;
    assert!(script.contains("'日本; é'"));
    let twin = routine(client, schema, "twin", "a decimal(10,2)").await;
    let script = round_trip(client, schema, &twin, "DROP FUNCTION twin").await;
    assert!(script.contains("FUNCTION `twin`"));
    round_trip(client, schema, &view("v `é"), "DROP VIEW `v ``é`").await;
    round_trip(client, schema, &ScriptOf::Table("t `é".into()), "DROP TABLE `t ``é`").await;

    for sql in [
        "CREATE TRIGGER `t é` BEFORE INSERT ON `t ``é` FOR EACH ROW SET NEW.a = 'x'",
        "SET @jbdb_mode = @@sql_mode",
        "SET sql_mode = 'PIPES_AS_CONCAT'",
        "CREATE FUNCTION piped() RETURNS varchar(9) DETERMINISTIC RETURN 'a' || 'b'",
        "SET sql_mode = @jbdb_mode",
    ] {
        run(client, sql).await;
    }

    let script = client
        .create_script(schema, &ScriptOf::Table("t `é".into()))
        .await
        .unwrap();
    assert!(
        script.starts_with("-- Not in this script: trigger t é\nCREATE TABLE"),
        "{script}"
    );
    let piped = routine(client, schema, "piped", "").await;
    let script = client.create_script(schema, &piped).await.unwrap();
    assert!(
        script.starts_with("-- Made with sql_mode 'PIPES_AS_CONCAT'. Set it"),
        "{script}"
    );

    // A user who may run these and select from them, and no more.
    for sql in [
        "DROP USER IF EXISTS jbdb_scratch",
        "CREATE USER jbdb_scratch IDENTIFIED BY ''",
        "GRANT SELECT, EXECUTE ON jbdb_scratch.* TO jbdb_scratch",
    ] {
        run(client, sql).await;
    }

    let mut low = request.clone();
    low.connection.user = "jbdb_scratch".into();
    low.password = None;
    let mut reader = connect(&low).await;
    refused(&mut reader, schema, &view("v `é"), "may not read this definition").await;
    let hidden = ScriptOf::Routine(Routine {
        name: "twin".into(),
        arguments: String::new(),
        kind: Procedure,
        id: None,
    });
    refused(&mut reader, schema, &hidden, "may not read this definition").await;
    reader.close().await;
    run(client, "DROP USER jbdb_scratch").await;
}
