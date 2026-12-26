//! Saving all rows of a query to a CSV file, against the live servers.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dbfinch::csv_file::{CsvOut, Disk, Progress};
use dbfinch::db::{ConnectRequest, DbClient, DbError, ExecOptions, Exported};
use dbfinch::worker::{Command, Event};
use tokio_util::sync::CancellationToken;

use crate::common::*;

/// What differs between the engines.
struct Dialect {
    /// Creates `export_rows (id, note)` with two rows, and a temporary table
    /// `kept` with one.
    setup: &'static [&'static str],
    rows: &'static str,
    kept: &'static str,
    session: &'static str,
    /// One row: NULL, empty text, 5,000 characters, all 256 byte values, empty
    /// bytes, Unicode with quotes and a line break, a date with a fraction, an
    /// exact number.
    values: &'static str,
    /// 200,000 rows of a number and 250 characters.
    many: &'static str,
    endless: &'static str,
    sleep: &'static str,
    broken: &'static str,
    /// A line after the first that fails while rows are read.
    fails_late: &'static str,
    /// 1 MB of text, and 100 KB of bytes.
    large: &'static str,
    /// 2 MB of rows at once, and one more after a long wait.
    slow_end: &'static str,
}

const SQL_SERVER: Dialect = Dialect {
    setup: &[
        "CREATE TABLE dbo.export_rows (id int NOT NULL PRIMARY KEY, note nvarchar(50) NULL)",
        "INSERT INTO dbo.export_rows VALUES (1, N'one'), (2, NULL)",
        "CREATE TABLE #kept (a int); INSERT INTO #kept VALUES (7)",
    ],
    rows: "dbo.export_rows",
    kept: "SELECT a FROM #kept",
    session: "SELECT @@SPID",
    values: "WITH d AS (SELECT n FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9),(10),(11),(12),(13),(14),(15)) v(n)) \
             SELECT CAST(NULL AS int) AS a, N'' AS b, REPLICATE(CAST(N'é' AS nvarchar(max)), 5000) AS c, \
             CONVERT(varbinary(max), (SELECT CONVERT(char(2), CONVERT(binary(1), h.n * 16 + l.n), 2) FROM d h CROSS JOIN d l ORDER BY h.n, l.n FOR XML PATH('')), 2) AS d, \
             0x AS e, N'日本 \"🚀\"' + CHAR(10) + N',x' AS f, CAST('2026-01-02 03:04:05.1200000' AS datetime2) AS g, \
             CAST(90071992547409.9301 AS money) AS h",
    many: "SELECT TOP (200000) ROW_NUMBER() OVER (ORDER BY (SELECT 1)) AS n, REPLICATE('x', 250) AS t \
           FROM sys.all_objects a CROSS JOIN sys.all_objects b ORDER BY n",
    endless: "SELECT a.object_id, REPLICATE('x', 250) AS t FROM sys.all_objects a CROSS JOIN sys.all_objects b CROSS JOIN sys.all_objects c",
    sleep: "SELECT COUNT_BIG(*) FROM sys.all_objects a CROSS JOIN sys.all_objects b CROSS JOIN sys.all_objects c CROSS JOIN sys.all_objects d",
    broken: "SELECT 1 AS a,\n nope FROM dbo.export_rows",
    fails_late: "SELECT TOP (100000) 1 / (90000 - ROW_NUMBER() OVER (ORDER BY (SELECT 1))) AS a\nFROM sys.all_objects a CROSS JOIN sys.all_objects b",
    large: "SELECT REPLICATE(CAST(N'é' AS nvarchar(max)), 500000) AS a, \
            CAST(REPLICATE(CAST('x' AS varchar(max)), 100000) AS varbinary(max)) AS b",
    slow_end: "SELECT t FROM (SELECT TOP (8000) REPLICATE('x', 250) AS t FROM sys.all_objects a CROSS JOIN sys.all_objects b) r \
               UNION ALL SELECT CAST(COUNT_BIG(*) AS varchar(20)) FROM sys.all_objects a CROSS JOIN sys.all_objects b \
               CROSS JOIN sys.all_objects c CROSS JOIN sys.all_objects d OPTION (MAXDOP 1)",
};

const POSTGRES: Dialect = Dialect {
    setup: &[
        "CREATE TABLE jbdb_scratch.export_rows (id int NOT NULL PRIMARY KEY, note varchar(50) NULL)",
        "INSERT INTO jbdb_scratch.export_rows VALUES (1, 'one'), (2, NULL)",
        "CREATE TEMP TABLE kept AS SELECT 7 AS a",
    ],
    rows: "jbdb_scratch.export_rows",
    kept: "SELECT a FROM kept",
    session: "SELECT pg_backend_pid()",
    values: "SELECT NULL::int AS a, ''::text AS b, repeat('é', 5000) AS c, \
             decode((SELECT string_agg(lpad(to_hex(g), 2, '0'), '' ORDER BY g) FROM generate_series(0, 255) g), 'hex') AS d, \
             ''::bytea AS e, E'日本 \"🚀\"\\n,x' AS f, '2026-01-02 03:04:05.12'::timestamp AS g, 90071992547409.9301::numeric(19, 4) AS h",
    many: "SELECT g AS n, repeat('x', 250) AS t FROM generate_series(1, 200000) g",
    // In FROM, the server would build the whole list before the first row.
    endless: "SELECT generate_series(1, 2000000000) AS n, repeat('x', 250) AS t",
    sleep: "SELECT pg_sleep(30)",
    broken: "SELECT 1 AS a,\n nope FROM jbdb_scratch.export_rows",
    fails_late: "SELECT 1 / (90000 - g) AS a\nFROM generate_series(1, 100000) g",
    large: "SELECT repeat('é', 500000) AS a, decode(repeat('78', 100000), 'hex') AS b",
    slow_end: "SELECT repeat('x', 250) AS t FROM generate_series(1, 8000) UNION ALL SELECT '' FROM pg_sleep(30)",
};

const MYSQL: Dialect = Dialect {
    setup: &[
        "CREATE TABLE export_rows (id int NOT NULL PRIMARY KEY, note varchar(50) NULL)",
        "INSERT INTO export_rows VALUES (1, 'one'), (2, NULL)",
        "CREATE TEMPORARY TABLE kept AS SELECT 7 AS a",
        "CREATE TABLE digits (n int NOT NULL PRIMARY KEY)",
        "INSERT INTO digits VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)",
        "SET SESSION group_concat_max_len = 100000",
    ],
    rows: "export_rows",
    kept: "SELECT a FROM kept",
    session: "SELECT CONNECTION_ID()",
    values: "SELECT CAST(NULL AS SIGNED) AS a, '' AS b, REPEAT('é', 5000) AS c, \
             UNHEX((SELECT GROUP_CONCAT(LPAD(HEX(a.n + 10 * b.n + 100 * c.n), 2, '0') ORDER BY a.n + 10 * b.n + 100 * c.n SEPARATOR '') \
                    FROM digits a CROSS JOIN digits b CROSS JOIN digits c WHERE a.n + 10 * b.n + 100 * c.n < 256)) AS d, \
             CAST('' AS BINARY) AS e, '日本 \"🚀\"\\n,x' AS f, CAST('2026-01-02 03:04:05.12' AS DATETIME(2)) AS g, \
             CAST(90071992547409.9301 AS DECIMAL(19, 4)) AS h",
    many: "SELECT 1 + a.n + 10 * b.n + 100 * c.n + 1000 * d.n + 10000 * e.n + 100000 * f.n AS n, REPEAT('x', 250) AS t \
           FROM digits a CROSS JOIN digits b CROSS JOIN digits c CROSS JOIN digits d CROSS JOIN digits e CROSS JOIN digits f \
           WHERE f.n < 2",
    endless: "SELECT a.n, REPEAT('x', 250) AS t FROM digits a CROSS JOIN digits b CROSS JOIN digits c CROSS JOIN digits d \
              CROSS JOIN digits e CROSS JOIN digits f CROSS JOIN digits g CROSS JOIN digits h CROSS JOIN digits i",
    sleep: "SELECT SLEEP(30)",
    broken: "SELECT 1 AS a,\n nope FROM export_rows",
    fails_late: "SELECT a.n + 10 * b.n + 100 * c.n + 1000 * d.n AS n, \
                 (SELECT IF(a.n + 10 * b.n + 100 * c.n + 1000 * d.n < 9000, 1, x.n) FROM digits x \
                  WHERE x.n < IF(a.n + 10 * b.n + 100 * c.n + 1000 * d.n < 9000, 1, 2)) AS a\n\
                 FROM digits a CROSS JOIN digits b CROSS JOIN digits c CROSS JOIN digits d",
    large: "SELECT REPEAT('é', 500000) AS a, CAST(REPEAT('x', 100000) AS BINARY) AS b",
    slow_end: "SELECT REPEAT('x', 250) AS t FROM digits a CROSS JOIN digits b CROSS JOIN digits c CROSS JOIN digits d \
               UNION ALL SELECT SLEEP(30)",
};

/// A new folder that is deleted at the end.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "dbfinch-export-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn target(&self) -> PathBuf {
        self.0.join("out.csv")
    }

    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.0).unwrap();
        entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Reads a whole CSV file: the header, then the rows.
fn parse(path: &Path) -> Vec<Vec<String>> {
    let text = fs::read_to_string(path).unwrap();
    let mut text = text
        .strip_prefix('\u{feff}')
        .expect("a byte order mark")
        .chars()
        .peekable();
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;

    while let Some(c) = text.next() {
        match c {
            '"' if quoted && text.peek() == Some(&'"') => cell.push(text.next().unwrap()),
            '"' => quoted = !quoted,
            ',' if !quoted => row.push(std::mem::take(&mut cell)),
            '\r' if !quoted => {
                assert_eq!(text.next(), Some('\n'));
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
            }
            c => cell.push(c),
        }
    }

    assert!(
        !quoted && cell.is_empty() && row.is_empty(),
        "the file ends in the middle of a row"
    );
    rows
}

async fn save_with(
    client: &mut DbClient,
    sql: &str,
    cancel: &CancellationToken,
) -> Result<(Exported, Vec<Vec<String>>), DbError> {
    let folder = Folder::new();
    let (_, saved) = client.export_to_file(sql, folder.target(), cancel, |_| {}).await;

    match saved {
        Ok(done) => {
            assert_eq!(folder.names(), ["out.csv"]);
            assert_eq!(fs::metadata(folder.target()).unwrap().len(), done.bytes);
            let rows = parse(&folder.target());
            assert_eq!(rows.len() as u64, done.rows + 1);
            Ok((done, rows))
        }
        Err(error) => {
            assert!(folder.names().is_empty(), "left {:?}", folder.names());
            Err(error)
        }
    }
}

async fn save(client: &mut DbClient, sql: &str) -> Vec<Vec<String>> {
    match save_with(client, sql, &CancellationToken::new()).await {
        Ok((_, mut rows)) => {
            rows.remove(0);
            rows
        }
        Err(error) => panic!("export failed: {sql}\n{}", error.message),
    }
}

/// A disk that fails or hangs after some writes.
#[derive(Clone, Default)]
struct BadDisk {
    full_after: Option<usize>,
    stalled: Arc<AtomicBool>,
    writes: Arc<AtomicUsize>,
}

impl Disk for BadDisk {
    fn write(&self, file: &mut fs::File, bytes: &[u8]) -> io::Result<()> {
        while self.stalled.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }

        if self.full_after == Some(self.writes.fetch_add(1, Ordering::SeqCst)) {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "The disk is full."));
        }

        file.write_all(bytes)
    }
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

/// The same checks for every engine. Leaves the client in the state of `setup`.
async fn shared(dialect: &Dialect, request: &ConnectRequest) -> DbClient {
    let mut client = connect(request).await;

    for sql in dialect.setup {
        run(&mut client, sql).await;
    }

    let session = scalar(&mut client, dialect.session).await;
    let all = format!("SELECT id, note FROM {} ORDER BY id", dialect.rows);

    // Every kind of value arrives whole.
    let row = save(&mut client, dialect.values).await.remove(0);
    let bytes: String = (0..=255).map(|b| format!("{b:02X}")).collect();
    assert_eq!(row[0], "");
    assert_eq!(row[1], "");
    assert_eq!(row[2], "é".repeat(5000));
    assert_eq!(row[3], format!("0x{bytes}"));
    assert_eq!(row[4], "0x");
    assert_eq!(row[5], "日本 \"🚀\"\n,x");
    assert_eq!(row[6], "2026-01-02 03:04:05.12");
    assert_eq!(row[7], "90071992547409.9301");

    let row = save(&mut client, dialect.large).await.remove(0);
    assert!(row[0] == "é".repeat(500_000), "{} bytes", row[0].len());
    assert!(
        row[1] == format!("0x{}", "78".repeat(100_000)),
        "{} bytes",
        row[1].len()
    );

    // More rows and bytes than the grid takes.
    let rows = save(&mut client, dialect.many).await;
    assert_eq!(rows.len(), 200_000);
    let text = "x".repeat(250);
    let mut numbers: Vec<u32> = rows
        .iter()
        .map(|row| {
            assert_eq!(row[1], text);
            row[0].parse().unwrap()
        })
        .collect();
    numbers.sort_unstable();
    assert!(numbers.into_iter().eq(1..=200_000), "every row once");

    // No rows still gives a header.
    let empty = format!("SELECT id AS \"x,y\" FROM {} WHERE id < 0", dialect.rows);
    let (done, rows) = save_with(&mut client, &empty, &CancellationToken::new()).await.unwrap();
    assert_eq!((done.rows, rows), (0, vec![vec!["x,y".to_owned()]]));

    // Temporary tables of the session can be read.
    assert_eq!(save(&mut client, dialect.kept).await, [["7"]]);
    assert!(!client.in_transaction());

    // Errors keep their line, and leave no file.
    let error = save_with(&mut client, dialect.broken, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.message.contains("nope"), "{}", error.message);
    save_with(&mut client, dialect.fails_late, &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(scalar(&mut client, dialect.session).await, session);

    // Inside the user's transaction.
    let mut other = connect(request).await;

    for commit in [false, true] {
        client.begin().await.unwrap();
        run(&mut client, &format!("INSERT INTO {} VALUES (3, 'mine')", dialect.rows)).await;
        assert_eq!(save(&mut client, &all).await.len(), 3, "own rows are in the file");
        assert!(client.in_transaction());

        for delay in [0, 1, 60, 170] {
            let error = save_with(&mut client, dialect.endless, &cancel_after(delay))
                .await
                .unwrap_err();
            assert!(error.is_cancelled(), "after {delay} ms: {}", error.message);
            assert!(client.in_transaction(), "after {delay} ms");
        }

        save_with(&mut client, dialect.broken, &CancellationToken::new())
            .await
            .unwrap_err();
        save_with(&mut client, dialect.fails_late, &CancellationToken::new())
            .await
            .unwrap_err();
        failing_files(dialect, &mut client).await;
        failing_while_waiting(dialect, &mut client).await;
        assert!(client.in_transaction());
        assert_eq!(save(&mut client, &all).await.len(), 3, "the insert is still there");

        if commit {
            client.commit().await.unwrap();
        } else {
            client.rollback().await.unwrap();
        }

        let count = format!("SELECT COUNT(*) FROM {}", dialect.rows);
        let expected = if commit { "3" } else { "2" };
        assert_eq!(scalar(&mut other, &count).await.as_deref(), Some(expected));
    }

    run(&mut client, &format!("DELETE FROM {} WHERE id = 3", dialect.rows)).await;

    // Cancel without a transaction, also while the server still thinks.
    for delay in [0, 1, 45, 120, 260] {
        let error = save_with(&mut client, dialect.endless, &cancel_after(delay))
            .await
            .unwrap_err();
        assert!(error.is_cancelled(), "after {delay} ms: {}", error.message);
    }

    let started = Instant::now();
    let error = save_with(&mut client, dialect.sleep, &cancel_after(100))
        .await
        .unwrap_err();
    assert!(error.is_cancelled(), "{}", error.message);
    assert!(started.elapsed() < Duration::from_secs(5));
    failing_files(dialect, &mut client).await;
    failing_while_waiting(dialect, &mut client).await;

    assert_eq!(scalar(&mut client, dialect.session).await, session, "the same session");
    assert_eq!(scalar(&mut client, dialect.kept).await.as_deref(), Some("7"));
    assert!(!client.in_transaction());

    // A stuck disk does not hold up another session on the same thread.
    let folder = Folder::new();
    let disk = BadDisk::default();
    let cancel = CancellationToken::new();
    let mut out = CsvOut::open_on(folder.target(), disk.clone(), &cancel, |_| {})
        .await
        .unwrap();
    disk.stalled.store(true, Ordering::SeqCst);
    let mut slowest = Duration::ZERO;
    let others = async {
        for _ in 0..10 {
            let started = Instant::now();
            scalar(&mut other, "SELECT 1").await;
            slowest = slowest.max(started.elapsed());
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        cancel.cancel();
        disk.stalled.store(false, Ordering::SeqCst);
    };
    let (saved, ()) = tokio::join!(client.export(dialect.endless, &mut out, &cancel), others);
    assert!(saved.unwrap_err().is_cancelled());
    out.discard().await;
    assert!(slowest < Duration::from_millis(500), "{slowest:?}");
    assert!(folder.names().is_empty());

    other.close().await;
    client
}

/// The disk fills up at once, and in the middle. With an open transaction, the
/// rest is read, so that the transaction is never at risk.
async fn failing_files(dialect: &Dialect, client: &mut DbClient) {
    for full_after in [0, 5] {
        let folder = Folder::new();
        let cancel = CancellationToken::new();
        let disk = BadDisk {
            full_after: Some(full_after),
            ..Default::default()
        };
        let read_on = Arc::new(AtomicBool::new(false));
        let seen = read_on.clone();
        let report = move |progress: Progress| seen.store(progress.draining, Ordering::SeqCst);
        let mut out = CsvOut::open_on(folder.target(), disk, &cancel, report).await.unwrap();
        let error = client.export(dialect.many, &mut out, &cancel).await.unwrap_err();
        assert_eq!(read_on.load(Ordering::SeqCst), client.in_transaction());
        assert!(!error.lost, "{}", error.message);
        assert!(out.failure().unwrap().contains("The disk is full."));
        out.discard().await;
        assert!(folder.names().is_empty());
    }
}

/// The disk fills up while the server looks for the next row. That is noticed
/// at once. In a transaction the rest is read, until a cancel.
async fn failing_while_waiting(dialect: &Dialect, client: &mut DbClient) {
    let folder = Folder::new();
    let inside = client.in_transaction();
    let cancel = if inside {
        cancel_after(1500)
    } else {
        CancellationToken::new()
    };
    let disk = BadDisk {
        full_after: Some(0),
        ..Default::default()
    };
    let read_on = Arc::new(AtomicBool::new(false));
    let seen = read_on.clone();
    let report = move |progress: Progress| seen.store(progress.draining, Ordering::SeqCst);
    let mut out = CsvOut::open_on(folder.target(), disk, &cancel, report).await.unwrap();
    let started = Instant::now();
    let error = client.export(dialect.slow_end, &mut out, &cancel).await.unwrap_err();
    assert!(error.is_cancelled(), "{}", error.message);
    assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    assert_eq!(read_on.load(Ordering::SeqCst), inside);
    assert!(out.failure().unwrap().contains("The disk is full."));
    out.discard().await;
    assert!(folder.names().is_empty());
}

pub async fn sql_server(request: &ConnectRequest) {
    let mut client = shared(&SQL_SERVER, request).await;
    let session = scalar(&mut client, SQL_SERVER.session).await;
    let open = "SELECT @@TRANCOUNT";

    // `GO` does not reach the server, and lines count from the start.
    let header = save_with(&mut client, "\nGO\nSELECT 1\nGO\n", &CancellationToken::new()).await;
    assert_eq!(header.unwrap().1, [[""], ["1"]]);
    let broken = "GO\n\nSELECT 1 AS a,\n nope FROM dbo.export_rows\nGO";
    let error = save_with(&mut client, broken, &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.line, Some(4), "{}", error.message);

    // A normal run, cancelled while the server holds back the end of a row.
    client.begin().await.unwrap();
    let options = ExecOptions {
        row_cap: 100_000,
        ..Default::default()
    };
    let (_, stopped) = run_with(&mut client, SQL_SERVER.slow_end, options, &cancel_after(1000)).await;
    let error = stopped.unwrap_err();
    assert!(error.is_cancelled(), "{}", error.message);
    assert!(client.in_transaction());
    assert_eq!(scalar(&mut client, open).await.as_deref(), Some("1"));
    assert_eq!(scalar(&mut client, SQL_SERVER.session).await, session);
    client.rollback().await.unwrap();

    // Limits of the session do not shorten the file, and stay.
    run(&mut client, "SET ROWCOUNT 5; SET TEXTSIZE 10").await;
    let long =
        "SELECT REPLICATE(CAST('x' AS varchar(max)), 100) AS t FROM (VALUES (1),(2),(3),(4),(5),(6),(7),(8)) v(n)";
    let rows = save(&mut client, long).await;
    assert_eq!((rows.len(), rows[0][0].len()), (8, 100));
    save_with(&mut client, SQL_SERVER.endless, &cancel_after(80))
        .await
        .unwrap_err();
    let kept = run(
        &mut client,
        "SELECT @@TEXTSIZE FROM (VALUES (1),(2),(3),(4),(5),(6),(7)) v(n)",
    )
    .await;
    assert_eq!(kept.results[0].table.row_count(), 5);
    assert_eq!(kept.cell(0, 0, 0).as_deref(), Some("10"));
    run(&mut client, "SET ROWCOUNT 0; SET TEXTSIZE -1").await;

    // It leaves no transaction behind.
    run(&mut client, "SET IMPLICIT_TRANSACTIONS ON").await;
    assert_eq!(save(&mut client, "SELECT id FROM dbo.export_rows").await.len(), 2);
    assert_eq!(scalar(&mut client, open).await.as_deref(), Some("0"));
    assert!(!client.in_transaction());
    run(&mut client, "SET IMPLICIT_TRANSACTIONS OFF").await;

    // With XACT_ABORT, stopping a query ends the transaction. A full disk must
    // not do that; a cancel does, as for every query.
    run(&mut client, "SET XACT_ABORT ON").await;
    client.begin().await.unwrap();
    run(&mut client, "INSERT INTO dbo.export_rows VALUES (3, 'mine')").await;
    failing_files(&SQL_SERVER, &mut client).await;
    assert!(client.in_transaction());
    assert_eq!(
        scalar(&mut client, "SELECT COUNT(*) FROM dbo.export_rows")
            .await
            .as_deref(),
        Some("3")
    );

    // While it reads the rest, Cancel still works.
    let folder = Folder::new();
    let cancel = cancel_after(300);
    let disk = BadDisk {
        full_after: Some(0),
        ..Default::default()
    };
    let draining = Arc::new(AtomicBool::new(false));
    let seen = draining.clone();
    let report = move |progress: Progress| seen.store(progress.draining, Ordering::SeqCst);
    let mut out = CsvOut::open_on(folder.target(), disk, &cancel, report).await.unwrap();
    let error = client.export(SQL_SERVER.endless, &mut out, &cancel).await.unwrap_err();
    assert!(error.is_cancelled(), "{}", error.message);
    assert!(draining.load(Ordering::SeqCst));
    assert!(!client.in_transaction(), "rolled back by the server");
    assert!(client.take_lost_transaction());
    out.discard().await;
    run(&mut client, "SET XACT_ABORT OFF").await;

    assert_eq!(scalar(&mut client, SQL_SERVER.session).await, session);
    client.close().await;

    // Cancel in the middle of a large value on a slow line.
    let slow = slowed(request, 3_000_000).await;
    let mut client = connect(&slow).await;
    let session = scalar(&mut client, SQL_SERVER.session).await;
    let large = "SELECT REPLICATE(CAST('x' AS varchar(max)), 6000000) AS t";
    let error = save_with(&mut client, large, &cancel_after(700)).await.unwrap_err();
    assert!(error.is_cancelled(), "{}", error.message);
    assert_eq!(scalar(&mut client, SQL_SERVER.session).await, session);
    client.close().await;
}

pub async fn postgres(request: &ConnectRequest) {
    let mut client = shared(&POSTGRES, request).await;
    run(
        &mut client,
        "CREATE SEQUENCE jbdb_scratch.unused; CREATE FUNCTION jbdb_scratch.writes_temp() RETURNS int LANGUAGE sql AS \
         $$ INSERT INTO pg_temp.kept VALUES (8) RETURNING a $$; \
         CREATE FUNCTION jbdb_scratch.writes_table() RETURNS int LANGUAGE sql AS \
         $$ INSERT INTO jbdb_scratch.export_rows VALUES (50, 'x') RETURNING id $$; \
         CREATE FUNCTION jbdb_scratch.changes_setting() RETURNS text LANGUAGE sql AS \
         $$ SELECT set_config('application_name', 'changed', false) $$",
    )
    .await;

    // Nothing a function does is kept, with and without a transaction.
    for inside in [false, true] {
        if inside {
            // Opened by hand, with a comment between the words.
            run(&mut client, "START /* note */ TRANSACTION").await;
            run(&mut client, "INSERT INTO jbdb_scratch.export_rows VALUES (3, 'mine')").await;
        }

        assert_eq!(save(&mut client, "SELECT jbdb_scratch.writes_temp()").await, [["8"]]);
        assert_eq!(
            save(&mut client, "SELECT jbdb_scratch.changes_setting()").await,
            [["changed"]]
        );
        let error = save_with(
            &mut client,
            "SELECT jbdb_scratch.writes_table()",
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(error.message.contains("read-only transaction"), "{}", error.message);
        assert_eq!(client.in_transaction(), inside);
        assert_eq!(
            scalar(&mut client, "SELECT count(*) FROM kept").await.as_deref(),
            Some("1")
        );
        assert_eq!(
            scalar(&mut client, "SHOW application_name").await.as_deref(),
            Some("DBFinch")
        );
        assert_eq!(
            scalar(&mut client, "SHOW transaction_read_only").await.as_deref(),
            Some("off")
        );
    }

    run(
        &mut client,
        "INSERT INTO jbdb_scratch.export_rows VALUES (4, 'still writable')",
    )
    .await;
    client.rollback().await.unwrap();

    // Inside a transaction that only reads.
    run(&mut client, "START TRANSACTION READ ONLY").await;
    assert_eq!(save(&mut client, "SELECT jbdb_scratch.writes_temp()").await, [["8"]]);
    assert!(client.in_transaction());
    assert_eq!(
        scalar(&mut client, "SHOW transaction_read_only").await.as_deref(),
        Some("on")
    );
    client.rollback().await.unwrap();

    // Settings of the session do not change the file, and stay.
    run(&mut client, "SET bytea_output = 'escape'").await;
    assert_eq!(save(&mut client, "SELECT '\\x00ff'::bytea").await, [["0x00FF"]]);
    assert_eq!(
        scalar(&mut client, "SHOW bytea_output").await.as_deref(),
        Some("escape")
    );
    run(&mut client, "SET client_encoding = 'LATIN1'").await;
    assert_eq!(save(&mut client, "SELECT chr(233) || 'x'").await, [["éx"]]);
    assert_eq!(
        scalar(&mut client, "SHOW client_encoding").await.as_deref(),
        Some("LATIN1")
    );
    run(&mut client, "RESET client_encoding; RESET bytea_output").await;

    // A transaction that already failed refuses, and stays as it is.
    client.begin().await.unwrap();
    let DbClient::Postgres(connection) = &mut client else {
        panic!("not PostgreSQL");
    };
    connection.simple("SELECT 1/0").await.unwrap_err();
    let error = save_with(&mut client, "SELECT 1", &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.message.contains("25P02"), "{}", error.message);
    assert!(client.in_transaction());
    client.rollback().await.unwrap();

    // Cancel while the query waits for a table that someone else has locked.
    let mut other = connect(request).await;
    run(
        &mut other,
        "BEGIN; LOCK TABLE jbdb_scratch.export_rows IN ACCESS EXCLUSIVE MODE",
    )
    .await;
    let started = Instant::now();
    let waits = "SELECT * FROM jbdb_scratch.export_rows";
    let error = save_with(&mut client, waits, &cancel_after(200)).await.unwrap_err();
    assert!(error.is_cancelled() && started.elapsed() < Duration::from_secs(5));
    run(&mut other, "ROLLBACK").await;
    assert_eq!(save(&mut client, waits).await.len(), 2);

    // Large values do not hold up another session for long.
    let large = "SELECT repeat('x', 20000000) AS t FROM generate_series(1, 6)";
    let folder = Folder::new();
    let done = AtomicBool::new(false);
    let mut slowest = Duration::ZERO;
    let cancel = CancellationToken::new();
    let work = async {
        let (_, saved) = client.export_to_file(large, folder.target(), &cancel, |_| {}).await;
        done.store(true, Ordering::SeqCst);
        saved.unwrap()
    };
    let others = async {
        // A cancel is not held up either.
        let started = Instant::now();
        let options = ExecOptions::default();
        let (_, stopped) = run_with(&mut other, "SELECT pg_sleep(30)", options, &cancel_after(50)).await;
        assert!(stopped.unwrap_err().is_cancelled());
        let waited = started.elapsed();
        assert!(waited < Duration::from_millis(550), "{waited:?}");

        while !done.load(Ordering::SeqCst) {
            let started = Instant::now();
            scalar(&mut other, "SELECT 1").await;
            slowest = slowest.max(started.elapsed());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let (saved, ()) = tokio::join!(work, others);
    assert_eq!(saved.rows, 6);
    assert!(saved.bytes > 120_000_000);
    println!("slowest answer beside 20 MB values: {slowest:?}");
    assert!(slowest < Duration::from_millis(500), "{slowest:?}");

    other.close().await;
    client.close().await;
    through_the_worker(request).await;
}

/// The commands and events that the window uses.
async fn through_the_worker(request: &ConnectRequest) {
    let folder = Folder::new();
    let target = folder.target();
    let worker = dbfinch::worker::start(Arc::new(|| {}));
    let next = || worker.events.recv_timeout(Duration::from_secs(10)).expect("an event");
    let mut progress = 0;
    let mut finished = |run: u64| loop {
        match next() {
            Event::ExportProgress { run_id, .. } if run_id == run => progress += 1,
            Event::ExportFinished { run_id, result, .. } if run_id == run => return result,
            _ => {}
        }
    };
    let execute = |run_id: u64, sql: &str| {
        worker.send(Command::Execute {
            session: 1,
            run_id,
            sql: sql.into(),
            options: ExecOptions::default(),
            manual: false,
        });

        loop {
            if let Event::RunFinished { result, connection, .. } = next() {
                result.unwrap();
                return connection;
            }
        }
    };
    let export = |run_id: u64, sql: &str, connection: Option<u64>| {
        worker.send(Command::Export {
            session: 1,
            run_id,
            sql: sql.into(),
            target: target.clone(),
            connection,
        });
    };
    let request = request.clone();
    worker.send(Command::Open { session: 1, request });

    // The temporary table hides a permanent one with the same name.
    execute(1, "CREATE TABLE jbdb_scratch.shown AS SELECT 'permanent' AS a");
    execute(
        2,
        "SET search_path = pg_temp, jbdb_scratch; CREATE TEMP TABLE shown AS SELECT 'temporary' AS a",
    );
    let connection = execute(3, "SELECT a FROM shown");
    assert!(connection.is_some());
    assert_eq!(execute(4, "SELECT 1"), connection);
    export(5, "SELECT a FROM shown", connection);
    assert_eq!(finished(5).unwrap().rows, 1);
    assert_eq!(parse(&target)[1], ["temporary"]);

    worker.send(Command::Reconnect { session: 1 });
    export(6, "SELECT a FROM shown", connection);
    let error = finished(6).unwrap_err();
    assert!(error.message.contains("connection was replaced"), "{}", error.message);
    assert_eq!(parse(&target)[1], ["temporary"], "the old file stays");
    export(7, "SELECT a FROM jbdb_scratch.shown", None);
    finished(7).unwrap();
    assert_eq!(parse(&target)[1], ["permanent"]);

    // The guard is checked again.
    export(8, "DELETE FROM jbdb_scratch.shown", None);
    assert!(finished(8).unwrap_err().message.starts_with("Only a query that reads"));

    // Cancel, then close the session, then the whole worker, in the middle.
    export(9, POSTGRES.endless, None);
    std::thread::sleep(Duration::from_millis(700));
    worker.send(Command::Cancel { session: 1 });
    assert!(finished(9).unwrap_err().is_cancelled());
    assert!((1..=4).contains(&progress), "{progress} reports");
    assert_eq!(folder.names(), ["out.csv"]);

    export(10, POSTGRES.endless, None);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(folder.names().len(), 2);
    drop(worker);
    dbfinch::csv_file::wait_for_writers(Duration::from_secs(3));
    assert_eq!(folder.names(), ["out.csv"]);
    assert_eq!(parse(&target)[1], ["permanent"]);
}

pub async fn mysql(request: &ConnectRequest) {
    let mut client = shared(&MYSQL, request).await;
    // `mysql_read_only` has allowed functions that write.
    run(
        &mut client,
        "CREATE FUNCTION writes_table() RETURNS int MODIFIES SQL DATA NOT DETERMINISTIC \
         BEGIN INSERT INTO export_rows VALUES (50, 'x'); RETURN 1; END",
    )
    .await;
    run(
        &mut client,
        "CREATE FUNCTION writes_temp() RETURNS int MODIFIES SQL DATA NOT DETERMINISTIC \
         BEGIN INSERT INTO kept VALUES (8); RETURN 1; END",
    )
    .await;
    let count = "SELECT COUNT(*) FROM export_rows";
    let writes = "SELECT writes_table() AS a";

    // Allowed even when only reading, so it must be undone.
    for inside in [false, true] {
        if inside {
            client.begin().await.unwrap();
        }

        assert_eq!(save(&mut client, "SELECT writes_temp() AS a").await, [["1"]]);
        let kept = scalar(&mut client, "SELECT COUNT(*) FROM kept").await;
        assert_eq!(kept.as_deref(), Some("1"));
        assert_eq!(client.in_transaction(), inside);
    }

    client.rollback().await.unwrap();

    let error = save_with(&mut client, writes, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.message.contains("READ ONLY transaction"), "{}", error.message);
    assert_eq!(scalar(&mut client, count).await.as_deref(), Some("2"));

    // In the user's transaction, and with a savepoint of their own.
    run(&mut client, "START TRANSACTION").await;
    run(&mut client, "SAVEPOINT mine").await;
    run(&mut client, "INSERT INTO export_rows VALUES (3, 'mine')").await;
    assert_eq!(save(&mut client, writes).await, [["1"]]);
    assert_eq!(scalar(&mut client, count).await.as_deref(), Some("3"), "undone");
    run(&mut client, "ROLLBACK TO SAVEPOINT mine").await;
    assert_eq!(scalar(&mut client, count).await.as_deref(), Some("2"));
    assert!(client.in_transaction());
    client.rollback().await.unwrap();

    // The row limit of the session does not shorten the file, and stays.
    run(&mut client, "SET SESSION sql_select_limit = 5").await;
    let ten = "SELECT n FROM digits ORDER BY n";
    assert_eq!(save(&mut client, ten).await.len(), 10);
    save_with(&mut client, MYSQL.endless, &cancel_after(80))
        .await
        .unwrap_err();
    assert_eq!(run(&mut client, ten).await.results[0].table.row_count(), 5);
    run(&mut client, "SET SESSION sql_select_limit = 0").await;
    assert_eq!(save(&mut client, ten).await.len(), 10);
    run(&mut client, "SET SESSION sql_select_limit = DEFAULT").await;

    // Table locks stay, and so does the autocommit setting.
    let mut other = connect(request).await;
    run(&mut other, "SET SESSION lock_wait_timeout = 1").await;
    run(&mut client, "LOCK TABLES export_rows WRITE").await;
    assert_eq!(save(&mut client, "SELECT id FROM export_rows").await.len(), 2);
    save_with(&mut client, "SELECT nope FROM export_rows", &CancellationToken::new())
        .await
        .unwrap_err();
    let insert = "INSERT INTO export_rows VALUES (9, 'other')";
    let (_, blocked) = run_with(&mut other, insert, ExecOptions::default(), &CancellationToken::new()).await;
    assert!(blocked.unwrap_err().message.contains("Lock wait timeout"));
    run(&mut client, "UNLOCK TABLES").await;
    run(&mut client, "INSERT INTO export_rows VALUES (9, 'kept')").await;
    assert_eq!(
        scalar(&mut other, count).await.as_deref(),
        Some("3"),
        "commits by itself"
    );
    run(&mut client, "DELETE FROM export_rows WHERE id = 9").await;
    run(&mut client, "SET SESSION autocommit = 0").await;
    assert_eq!(save(&mut client, ten).await.len(), 10);
    assert_eq!(scalar(&mut client, "SELECT @@autocommit").await.as_deref(), Some("0"));
    client.rollback().await.unwrap();
    run(&mut client, "SET SESSION autocommit = 1").await;
    other.close().await;

    // Neither do these change what a rollback means.
    let session = scalar(&mut client, MYSQL.session).await;

    for completion in ["CHAIN", "RELEASE"] {
        run(&mut client, &format!("SET SESSION completion_type = '{completion}'")).await;
        assert_eq!(save(&mut client, ten).await.len(), 10);
        run(&mut client, "SET SESSION completion_type = 'NO_CHAIN'").await;
        assert_eq!(scalar(&mut client, MYSQL.session).await, session, "{completion}");
        assert!(!client.in_transaction(), "{completion}");
    }

    // The server reads this as two statements, whatever we think of it.
    run(&mut client, "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'").await;
    let hidden = r"SELECT '\'; DELETE FROM export_rows; -- '";
    let hidden_file = r"SELECT 'a\' INTO OUTFILE '/tmp/jbdb_hidden' #'";

    for sql in [hidden, hidden_file] {
        let error = save_with(&mut client, sql, &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            error.message.contains("NO_BACKSLASH_ESCAPES"),
            "{sql}: {}",
            error.message
        );
    }

    assert_eq!(scalar(&mut client, count).await.as_deref(), Some("2"));

    // This mode changes a backslash only between double quotes.
    run(&mut client, "SET SESSION sql_mode = 'ANSI_QUOTES'").await;
    assert_eq!(save(&mut client, r"SELECT 'it\'s'").await.len(), 1);
    let quoted = r#"SELECT 1 "a\"; DELETE FROM export_rows #""#;
    let error = save_with(&mut client, quoted, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.message.contains("ANSI_QUOTES"), "{}", error.message);
    run(&mut client, "SET SESSION sql_mode = DEFAULT").await;

    // Text that is not UTF-8 stops the export instead of changing.
    run(&mut client, "SET SESSION character_set_results = NULL").await;
    let latin = "SELECT CONVERT(UNHEX('E9') USING latin1) AS a FROM digits";
    let error = save_with(&mut client, latin, &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.message, "Row 1, column \"a\": this text is not UTF-8.");
    assert_eq!(scalar(&mut client, MYSQL.session).await, session);
    client.close().await;
}
