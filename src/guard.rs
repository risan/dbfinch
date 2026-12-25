//! The read-only guard (layer 1) and the danger check for writes.
//!
//! Read-only: every statement must be a plain query, and text the parser
//! cannot read is refused (fail closed).

use std::ops::ControlFlow;

use sqlparser::ast::{SetExpr, Statement, Visit, Visitor};
use sqlparser::dialect::{Dialect, MsSqlDialect, MySqlDialect, PostgreSqlDialect};
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::config::Engine;
use crate::sqltext;

pub fn dialect(engine: Engine) -> Box<dyn Dialect> {
    match engine {
        Engine::SqlServer => Box::new(MsSqlDialect {}),
        Engine::Postgres => Box::new(PostgreSqlDialect {}),
        Engine::MySql => Box::new(MySqlDialect {}),
    }
}

/// Words that must not appear unquoted in a read-only batch: `SELECT … INTO`,
/// `EXPLAIN ANALYZE` and locking table hints. Quoted, they are only names.
const DENIED_KEYWORDS: &[&str] = &["INTO", "ANALYZE", "UPDLOCK", "XLOCK", "TABLOCKX", "HOLDLOCK"];

/// T-SQL statement words. SQL Server needs no `;` between statements, so in
/// `SELECT 1 SHUTDOWN` the parser sees an alias and the server a second
/// statement. All are reserved there: no query needs one unquoted.
const TSQL_STATEMENT_WORDS: &[&str] = &[
    "ALTER",
    "BACKUP",
    "BEGIN",
    "BULK",
    "CHECKPOINT",
    "COMMIT",
    "CREATE",
    "DBCC",
    "DECLARE",
    "DELETE",
    "DENY",
    "DROP",
    "EXEC",
    "EXECUTE",
    "GRANT",
    "INSERT",
    "KILL",
    "RECONFIGURE",
    "RESTORE",
    "REVERT",
    "REVOKE",
    "ROLLBACK",
    "SAVE",
    "SETUSER",
    "SHUTDOWN",
    "TRUNCATE",
    "UPDATE",
    "UPDATETEXT",
    "WAITFOR",
    "WRITETEXT",
];

/// Functions that write, take locks, reach other servers, or run statements.
/// Matched quoted or not: Postgres resolves `"set_config"(…)` like `set_config(…)`.
const DENIED_FUNCTIONS: &[&str] = &[
    "OPENROWSET",
    "OPENQUERY",
    "OPENDATASOURCE",
    "NEXTVAL",
    "SETVAL",
    "PG_TERMINATE_BACKEND",
    "PG_CANCEL_BACKEND",
    "PG_RELOAD_CONF",
    "PG_ROTATE_LOGFILE",
    "PG_LOGICAL_EMIT_MESSAGE",
    "PG_CREATE_RESTORE_POINT",
    "PG_SWITCH_WAL",
    "SET_CONFIG",
    "LOWRITE",
    "DBLINK",
    "GET_LOCK",
    "RELEASE_LOCK",
    "RELEASE_ALL_LOCKS",
    "LOAD_FILE",
];

/// Function families matched by prefix when called: `lo_put(…)`,
/// `dblink_exec(…)`, `pg_try_advisory_xact_lock_shared(…)`, ….
const DENIED_FUNCTION_PREFIXES: &[&str] = &["LO_", "DBLINK_", "PG_ADVISORY_", "PG_TRY_ADVISORY_"];

/// Checks that `sql` only reads. `Err` holds the reason to show the user.
pub fn check_read_only(engine: Engine, sql: &str) -> Result<(), String> {
    let batches = batches(engine, sql);

    if batches.is_empty() {
        return Err("Nothing to run.".into());
    }

    for batch in batches {
        let statements = parse(engine, batch).map_err(|e| {
            format!("Read-only connection: the statement could not be checked, so it was not run ({e}).")
        })?;
        check_statements(engine, batch, &statements)?;
    }

    Ok(())
}

/// Checks that `sql` is one query that only reads: saving its rows to a file
/// runs it again. `Err` holds the reason to show the user.
pub fn check_export(engine: Engine, sql: &str) -> Result<(), String> {
    check_read_only(engine, sql).map_err(|reason| {
        reason
            .strip_prefix("Read-only connection: ")
            .map_or(reason.clone(), |rest| {
                format!("Only a query that reads can be saved to a file: {rest}")
            })
    })?;
    let batches = batches(engine, sql);
    let one = batches.len() == 1 && parse(engine, batches[0]).is_ok_and(|statements| statements.len() == 1);

    if one {
        Ok(())
    } else {
        Err("Only one query at a time can be saved to a file.".into())
    }
}

/// The parts of a script the server receives one by one.
fn batches(engine: Engine, sql: &str) -> Vec<&str> {
    match engine {
        Engine::SqlServer => sqltext::split_go_batches(sql).into_iter().map(|r| &sql[r]).collect(),
        _ => vec![sql],
    }
}

fn parse(engine: Engine, sql: &str) -> Result<Vec<Statement>, ParserError> {
    let dialect = dialect(engine);
    let mut tokens = Tokenizer::new(dialect.as_ref(), sql).tokenize_with_location()?;

    if engine == Engine::SqlServer {
        remove_query_hints(&mut tokens);
    }

    Parser::new(dialect.as_ref())
        .with_tokens_with_locations(tokens)
        .parse_statements()
}

/// The parser does not know `OPTION (…)`. The words inside are still checked:
/// `check_denied_words` reads the whole text.
fn remove_query_hints(tokens: &mut Vec<TokenWithSpan>) {
    let mut index = 0;

    while index < tokens.len() {
        if let Some(length) = query_hints_length(&tokens[index..]) {
            tokens.drain(index..index + length);
        } else {
            index += 1;
        }
    }
}

/// The length of the `OPTION (…)` clause that `tokens` starts with. `None`
/// unless it ends the statement and holds nothing but hints: SQL Server needs
/// no `;`, so any word after it can start another statement.
fn query_hints_length(tokens: &[TokenWithSpan]) -> Option<usize> {
    let mut rest = tokens
        .iter()
        .map(|token| &token.token)
        .enumerate()
        .filter(|(_, token)| !matches!(token, Token::Whitespace(_)));

    let starts = matches!(rest.next(), Some((0, Token::Word(word)))
            if word.quote_style.is_none() && word.value.eq_ignore_ascii_case("OPTION"))
        && matches!(rest.next(), Some((_, Token::LParen)))
        && matches!(rest.next(), Some((_, Token::Word(_))));

    if !starts {
        return None;
    }

    let mut depth = 1;

    while depth > 0 {
        match rest.next()?.1 {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Word(_)
            | Token::Number(..)
            | Token::SingleQuotedString(_)
            | Token::NationalStringLiteral(_)
            | Token::Comma
            | Token::Period
            | Token::Eq => {}
            _ => return None,
        }
    }

    match rest.next() {
        None => Some(tokens.len()),
        Some((index, Token::SemiColon)) => Some(index),
        Some(_) => None,
    }
}

fn check_statements(engine: Engine, sql: &str, statements: &[Statement]) -> Result<(), String> {
    if statements.is_empty() {
        return Err("Nothing to run.".into());
    }

    for statement in statements {
        if !is_allowed_top_level(statement) {
            return Err(format!(
                "Read-only connection: {} is not allowed. Only SELECT, WITH … SELECT, SHOW and EXPLAIN can run here.",
                statement_kind(statement)
            ));
        }

        let mut checker = NestedChecker::default();

        if let ControlFlow::Break(reason) = statement.visit(&mut checker) {
            return Err(format!("Read-only connection: {reason}"));
        }
    }

    check_denied_words(engine, sql)
}

fn is_allowed_top_level(statement: &Statement) -> bool {
    match statement {
        Statement::Query(_) => true,
        Statement::Explain { analyze, statement, .. } => !analyze && matches!(**statement, Statement::Query(_)),
        Statement::ExplainTable { .. }
        | Statement::ShowFunctions { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowStatus { .. }
        | Statement::ShowVariables { .. }
        | Statement::ShowCreate { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowCatalogs { .. }
        | Statement::ShowDatabases { .. }
        | Statement::ShowProcessList { .. }
        | Statement::ShowSchemas { .. }
        | Statement::ShowCharset { .. }
        | Statement::ShowObjects { .. }
        | Statement::ShowTables { .. }
        | Statement::ShowViews { .. }
        | Statement::ShowCollation { .. } => true,
        _ => false,
    }
}

/// Walks inside allowed statements: data-changing CTEs, SELECT … INTO and
/// locking clauses hide there.
#[derive(Default)]
struct NestedChecker {
    depth: usize,
}

impl Visitor for NestedChecker {
    type Break = String;

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<String> {
        self.depth += 1;

        if self.depth > 1 && !matches!(statement, Statement::Query(_)) {
            return ControlFlow::Break(format!("{} inside a query is not allowed.", statement_kind(statement)));
        }

        ControlFlow::Continue(())
    }

    fn post_visit_statement(&mut self, _statement: &Statement) -> ControlFlow<String> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &sqlparser::ast::Query) -> ControlFlow<String> {
        if !query.locks.is_empty() {
            return ControlFlow::Break("locking reads (FOR UPDATE / FOR SHARE) are not allowed.".into());
        }

        match query.body.as_ref() {
            SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_) => {
                ControlFlow::Break("a query that changes data is not allowed.".into())
            }
            _ => ControlFlow::Continue(()),
        }
    }

    fn pre_visit_select(&mut self, select: &sqlparser::ast::Select) -> ControlFlow<String> {
        if select.into.is_some() {
            return ControlFlow::Break("SELECT … INTO creates a table and is not allowed.".into());
        }

        ControlFlow::Continue(())
    }
}

fn check_denied_words(engine: Engine, sql: &str) -> Result<(), String> {
    // The server runs what is inside these comments; the parser may not see it.
    if engine == Engine::MySql && (sql.contains("/*!") || sql.contains("/*M!")) {
        return Err("Read-only connection: executable comments (/*! … */) are not allowed.".into());
    }

    let tokens = Tokenizer::new(dialect(engine).as_ref(), sql)
        .tokenize()
        .map_err(|e| format!("Read-only connection: the statement could not be checked ({e})."))?;

    // (upper-case word, quoted); other tokens are empty so "NEXT VALUE" must be adjacent.
    let words: Vec<(String, bool)> = tokens
        .iter()
        .filter_map(|token| match token {
            Token::Word(word) => Some((word.value.to_ascii_uppercase(), word.quote_style.is_some())),
            Token::LParen => Some(("(".to_owned(), false)),
            Token::Whitespace(_) => None,
            _ => Some((String::new(), false)),
        })
        .collect();

    for (index, (word, quoted)) in words.iter().enumerate() {
        let next = words.get(index + 1).map(|(w, _)| w.as_str());
        let called = next == Some("(");

        let denied_word = !quoted
            && (DENIED_KEYWORDS.contains(&word.as_str())
                || (engine == Engine::SqlServer && TSQL_STATEMENT_WORDS.contains(&word.as_str())));
        let denied_function = DENIED_FUNCTIONS.contains(&word.as_str())
            || (called && DENIED_FUNCTION_PREFIXES.iter().any(|p| word.starts_with(p)));

        if denied_word || denied_function {
            return Err(format!("Read-only connection: {word} is not allowed here."));
        }

        if *quoted {
            continue;
        }

        if word == "NEXT" && next == Some("VALUE") {
            return Err("Read-only connection: NEXT VALUE FOR changes a sequence and is not allowed.".into());
        }

        if word == "LOCK" && next == Some("IN") {
            return Err("Read-only connection: locking reads (LOCK IN SHARE MODE) are not allowed.".into());
        }
    }

    Ok(())
}

/// A short name for a statement, for messages: "INSERT", "DROP", ….
pub fn statement_kind(statement: &Statement) -> String {
    let text = statement.to_string();
    let mut words = text.split_whitespace();
    let first = words.next().unwrap_or("This statement").to_ascii_uppercase();

    match first.as_str() {
        "CREATE" | "DROP" | "ALTER" | "SHOW" | "START" | "BEGIN" => match words.next() {
            Some(second) => format!("{first} {}", second.to_ascii_uppercase()),
            None => first,
        },
        _ => first,
    }
}

/// What a batch would do on a writable connection.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WriteAnalysis {
    /// True when any statement is not a plain read.
    pub writes: bool,
    /// Statements that need a confirm: UPDATE/DELETE without WHERE, DROP, TRUNCATE, ALTER.
    pub dangers: Vec<String>,
    /// False when the parser could not read the text (a word scan was used).
    pub parsed: bool,
}

pub fn analyze_writes(engine: Engine, sql: &str) -> WriteAnalysis {
    let mut analysis = WriteAnalysis {
        parsed: true,
        ..Default::default()
    };

    for batch in batches(engine, sql) {
        match parse(engine, batch) {
            Ok(statements) => {
                analysis.writes |= check_statements(engine, batch, &statements).is_err();
                analysis.dangers.extend(statements.iter().filter_map(danger_of));
            }
            Err(_) => {
                analysis.writes = true;
                analysis.parsed = false;
                scan_dangers(engine, batch, &mut analysis.dangers);
            }
        }
    }

    analysis
}

fn danger_of(statement: &Statement) -> Option<String> {
    match statement {
        Statement::Update(update) if update.selection.is_none() => Some("UPDATE without WHERE".into()),
        Statement::Delete(delete) if delete.selection.is_none() => Some("DELETE without WHERE".into()),
        Statement::Truncate(_) => Some("TRUNCATE".into()),
        Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => None,
        _ => {
            let kind = statement_kind(statement);

            if kind.starts_with("DROP") || kind.starts_with("ALTER") {
                Some(kind)
            } else {
                None
            }
        }
    }
}

/// Word-level fallback when the parser cannot read the batch.
fn scan_dangers(engine: Engine, sql: &str, dangers: &mut Vec<String>) {
    for range in sqltext::split_statements(engine, sql) {
        let upper = sql[range].to_ascii_uppercase();
        let words: Vec<&str> = upper.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').collect();
        let first = words.iter().find(|w| !w.is_empty()).copied().unwrap_or("");
        let has_where = words.contains(&"WHERE");

        match first {
            "DROP" | "ALTER" | "TRUNCATE" => dangers.push(first.to_owned()),
            "UPDATE" | "DELETE" if !has_where => dangers.push(format!("{first} without WHERE")),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Engine; 3] = [Engine::SqlServer, Engine::Postgres, Engine::MySql];

    fn allowed(engine: Engine, sql: &str) -> bool {
        check_read_only(engine, sql).is_ok()
    }

    #[test]
    fn exports_one_query_that_reads() {
        for engine in Engine::ALL {
            assert_eq!(check_export(engine, "SELECT 1 AS a;"), Ok(()));
            assert!(
                check_export(engine, "SELECT 1; SELECT 2")
                    .unwrap_err()
                    .contains("one query")
            );
            let write = check_export(engine, "DELETE FROM t").unwrap_err();
            assert!(
                write.starts_with("Only a query that reads can be saved to a file: "),
                "{write}"
            );
        }

        assert!(check_export(Engine::SqlServer, "SELECT 1\nGO\nSELECT 2").is_err());
        assert!(check_export(Engine::SqlServer, "SELECT 1 SELECT 2").is_err());
    }

    #[test]
    fn allows_plain_queries_everywhere() {
        for engine in ALL {
            for sql in [
                "SELECT 1",
                "select 1;",
                "WITH x AS (SELECT 1 AS a) SELECT a FROM x",
                "SELECT 1; SELECT 2",
                "SELECT a FROM t WHERE b = 'DELETE FROM t'",
                "SELECT 1 -- DROP TABLE t",
                "SELECT 1 /* UPDATE t SET a = 1 */",
                "SELECT COUNT(*) FROM t GROUP BY a HAVING COUNT(*) > 1 ORDER BY 1",
            ] {
                assert!(
                    allowed(engine, sql),
                    "{engine:?} should allow: {sql}: {:?}",
                    check_read_only(engine, sql)
                );
            }
        }
    }

    #[test]
    fn allows_engine_specific_reads() {
        assert!(allowed(Engine::SqlServer, "SELECT TOP (10) * FROM dbo.agreements"));
        assert!(allowed(Engine::SqlServer, "SELECT TOP 10 name FROM sys.tables"));
        assert!(allowed(Engine::SqlServer, "SELECT 1\nGO\nSELECT 2"));
        assert!(allowed(Engine::Postgres, "SELECT * FROM t LIMIT 10"));
        assert!(allowed(Engine::MySql, "SELECT * FROM t LIMIT 10"));
        assert!(allowed(Engine::Postgres, "EXPLAIN SELECT * FROM t"));
        assert!(allowed(Engine::MySql, "EXPLAIN SELECT * FROM t"));
        assert!(allowed(Engine::MySql, "SHOW TABLES"));
        assert!(allowed(Engine::MySql, "SHOW DATABASES"));
        assert!(allowed(Engine::Postgres, "SHOW search_path"));
        assert!(allowed(Engine::Postgres, "SELECT \"into\" FROM t"));
    }

    #[test]
    fn refuses_writes_everywhere() {
        for engine in ALL {
            for sql in [
                "INSERT INTO t VALUES (1)",
                "UPDATE t SET a = 1",
                "DELETE FROM t",
                "CREATE TABLE x (a int)",
                "DROP TABLE t",
                "ALTER TABLE t ADD b int",
                "TRUNCATE TABLE t",
                "SELECT 1; DELETE FROM t",
                "SELECT 1 -- comment\n; UPDATE t SET a = 1",
                "SELECT 1 /* x */; DROP TABLE t",
                "SET x = 1",
                "COMMIT",
                "ROLLBACK",
                "BEGIN",
                "START TRANSACTION",
                "GRANT SELECT ON t TO u",
                "this is not sql",
                "",
            ] {
                assert!(!allowed(engine, sql), "{engine:?} should refuse: {sql}");
            }
        }
    }

    #[test]
    fn refuses_hidden_writes_sql_server() {
        for sql in [
            "SELECT * INTO new_table FROM t",
            "EXEC sp_who",
            "EXECUTE dbo.do_things",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE;",
            "SELECT * FROM OPENROWSET('SQLNCLI', 'Server=x;', 'SELECT 1')",
            "SELECT * FROM OPENQUERY(linked, 'SELECT 1')",
            "SELECT NEXT VALUE FOR dbo.seq",
            "SELECT * FROM t WITH (UPDLOCK)",
            "SELECT 1\nGO\nDELETE FROM t",
            "DECLARE @x int",
            "WAITFOR DELAY '00:00:10'",
        ] {
            assert!(!allowed(Engine::SqlServer, sql), "should refuse: {sql}");
        }
    }

    /// T-SQL needs no `;` between statements, so a reserved word the parser
    /// takes for an alias starts a second statement on the server.
    #[test]
    fn refuses_statements_disguised_as_aliases_sql_server() {
        for sql in [
            "SELECT 1 DELETE FROM t",
            "SELECT 1 delete FROM t WHERE a = 1",
            "SELECT 1 SHUTDOWN",
            "SELECT 1 COMMIT",
            "SELECT a FROM t ROLLBACK",
            "SELECT a FROM t EXEC (p)",
            "SELECT 1 CHECKPOINT",
            "SELECT 1 RECONFIGURE",
        ] {
            assert!(!allowed(Engine::SqlServer, sql), "should refuse: {sql}");
            assert!(analyze_writes(Engine::SqlServer, sql).writes, "is a write: {sql}");
        }

        assert!(allowed(Engine::SqlServer, "SELECT [delete], a AS [commit] FROM t"));
    }

    #[test]
    fn allows_query_hints_sql_server() {
        for sql in [
            "SELECT a FROM t OPTION (RECOMPILE)",
            "SELECT a FROM t ORDER BY a OPTION (MAXDOP 1);",
            "SELECT a FROM t UNION ALL SELECT a FROM u option(hash union, maxdop 1)",
            "WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 500) SELECT n FROM r OPTION (MAXRECURSION 0)",
            "SELECT a FROM t OPTION (USE HINT ('FORCE_LEGACY_CARDINALITY_ESTIMATION'), MAX_GRANT_PERCENT = 10)",
            "SELECT a FROM t OPTION (USE PLAN N'<ShowPlanXML />')",
            "SELECT a FROM t OPTION (OPTIMIZE FOR (@p = 'x;)', @q UNKNOWN))",
            "SELECT a FROM t OPTION (TABLE HINT (t, INDEX (ix), FORCESEEK))",
            "SELECT a FROM t /* ; */ OPTION /* ( */ (MAXDOP 1 /* ) */) -- done",
        ] {
            assert_eq!(check_export(Engine::SqlServer, sql), Ok(()), "{sql}");
            assert!(!analyze_writes(Engine::SqlServer, sql).writes, "only reads: {sql}");
        }

        let two =
            "SELECT 1 AS a OPTION (MAXDOP 1); SELECT 2 AS b OPTION (MAXDOP 1)\nGO\nSELECT 3 AS c OPTION (MAXDOP 1)";
        assert_eq!(check_read_only(Engine::SqlServer, two), Ok(()));
        assert!(check_export(Engine::SqlServer, two).unwrap_err().contains("one query"));
    }

    #[test]
    fn refuses_writes_beside_query_hints_sql_server() {
        for sql in [
            "SELECT a FROM t OPTION (MAXDOP 1) DELETE FROM t",
            "SELECT a FROM t OPTION (MAXDOP 1) sp_who",
            "SELECT a FROM t OPTION (MAXDOP 1); DELETE FROM t",
            "SELECT a FROM t OPTION (MAXDOP 1; DELETE FROM t)",
            "SELECT a FROM t OPTION (MAXDOP 1) OPTION (MAXDOP 1",
            "SELECT a FROM t OPTION (TABLE HINT (t, UPDLOCK))",
            "SELECT a FROM t OPTION (TABLE HINT (t, TABLOCKX))",
            "SELECT a INTO x FROM t OPTION (MAXDOP 1)",
            "SELECT 1 SHUTDOWN OPTION (MAXDOP 1)",
            "DELETE FROM t OPTION (MAXDOP 1)",
            "EXEC p OPTION (MAXDOP 1)",
            "SELECT a FROM t OPTION (MAXDOP 1 + 1)",
            "SELECT a FROM t ORDER BY a OPTION ()",
            "SELECT a FROM t ORDER BY a [OPTION] (MAXDOP 1)",
            "OPTION (MAXDOP 1)",
        ] {
            assert!(!allowed(Engine::SqlServer, sql), "should refuse: {sql}");
            assert!(analyze_writes(Engine::SqlServer, sql).writes, "may write: {sql}");
        }

        // Only SQL Server has the clause.
        for engine in [Engine::Postgres, Engine::MySql] {
            assert!(!allowed(engine, "SELECT a FROM t ORDER BY a OPTION (MAXDOP 1)"));
        }

        let a = analyze_writes(Engine::SqlServer, "UPDATE t SET a = 1 OPTION (MAXDOP 1)");
        assert!(a.parsed);
        assert_eq!(a.dangers, vec!["UPDATE without WHERE"]);
    }

    #[test]
    fn refuses_executable_comments_mysql() {
        for sql in [
            "SELECT 1 /*! INTO OUTFILE '/tmp/x' */",
            "SELECT 1 /*!50000 ; DELETE FROM t */",
            "SELECT 1 /*M! ; DELETE FROM t */",
            "SELECT 1 /*M!100100 INTO OUTFILE '/tmp/x' */",
        ] {
            assert!(!allowed(Engine::MySql, sql), "should refuse: {sql}");
        }

        assert!(allowed(Engine::MySql, "SELECT 1 /* wow! */"));
    }

    #[test]
    fn refuses_hidden_writes_postgres() {
        for sql in [
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "SELECT * INTO new_table FROM t",
            "SELECT nextval('seq')",
            "SELECT setval('seq', 1)",
            "COPY t TO STDOUT",
            "COPY t FROM '/tmp/x'",
            "DO $$ BEGIN DELETE FROM t; END $$",
            "CALL do_things()",
            "EXPLAIN ANALYZE SELECT 1",
            "EXPLAIN (ANALYZE) SELECT 1",
            "EXPLAIN ANALYZE DELETE FROM t",
            "SELECT * FROM t FOR UPDATE",
            "SELECT pg_terminate_backend(123)",
            "SET search_path = x",
            "BEGIN TRANSACTION READ WRITE",
            "VACUUM t",
        ] {
            assert!(!allowed(Engine::Postgres, sql), "should refuse: {sql}");
        }
    }

    #[test]
    fn refuses_hidden_writes_mysql() {
        for sql in [
            "SELECT * FROM t INTO OUTFILE '/tmp/x'",
            "SELECT * INTO @v FROM t",
            "LOAD DATA INFILE '/tmp/x' INTO TABLE t",
            "CALL do_things()",
            "SELECT * FROM t FOR UPDATE",
            "SELECT * FROM t LOCK IN SHARE MODE",
            "EXPLAIN ANALYZE SELECT 1",
            "SET autocommit = 0",
            "REPLACE INTO t VALUES (1)",
            "SELECT GET_LOCK('x', 10)",
        ] {
            assert!(!allowed(Engine::MySql, sql), "should refuse: {sql}");
        }
    }

    #[test]
    fn refuses_quoted_and_family_functions() {
        for sql in [
            "SELECT \"set_config\"('default_transaction_read_only', 'off', false)",
            "SELECT pg_catalog.\"nextval\"('s')",
            "SELECT pg_catalog.set_config('a', 'b', false)",
            "SELECT pg_advisory_lock_shared(1)",
            "SELECT pg_try_advisory_xact_lock_shared(1)",
            "SELECT lo_put(1, 0, '\\x00')",
            "SELECT lo_from_bytea(0, '\\x00')",
            "SELECT dblink_connect('x')",
            "SELECT * FROM dblink_send_query('c', 'DELETE FROM t')",
            "SELECT pg_logical_emit_message(true, 'x', 'y')",
            "SELECT pg_switch_wal()",
        ] {
            assert!(!allowed(Engine::Postgres, sql), "should refuse: {sql}");
        }

        for sql in [
            "SELECT `get_lock`('x', 1)",
            "SELECT RELEASE_LOCK('x')",
            "SELECT release_all_locks()",
        ] {
            assert!(!allowed(Engine::MySql, sql), "should refuse: {sql}");
        }

        assert!(!allowed(
            Engine::SqlServer,
            "SELECT * FROM [OPENQUERY](linked, 'SELECT 1')"
        ));
    }

    #[test]
    fn allows_names_that_only_look_like_functions() {
        assert!(allowed(Engine::Postgres, "SELECT lo_price, dblink_name FROM t"));
        assert!(allowed(Engine::Postgres, "SELECT \"into\", \"analyze\" FROM t"));
        assert!(allowed(Engine::MySql, "SELECT `into` FROM t"));
    }

    #[test]
    fn finds_dangers() {
        let a = analyze_writes(Engine::Postgres, "UPDATE t SET a = 1");
        assert!(a.writes);
        assert_eq!(a.dangers, vec!["UPDATE without WHERE"]);

        let a = analyze_writes(Engine::Postgres, "UPDATE t SET a = 1 WHERE id = 2");
        assert!(a.writes);
        assert!(a.dangers.is_empty());

        let a = analyze_writes(Engine::MySql, "DELETE FROM t");
        assert_eq!(a.dangers, vec!["DELETE without WHERE"]);

        let a = analyze_writes(Engine::SqlServer, "DROP TABLE t");
        assert_eq!(a.dangers, vec!["DROP TABLE"]);

        let a = analyze_writes(Engine::Postgres, "TRUNCATE t");
        assert_eq!(a.dangers, vec!["TRUNCATE"]);

        let a = analyze_writes(Engine::SqlServer, "ALTER TABLE t ADD b int");
        assert_eq!(a.dangers, vec!["ALTER TABLE"]);

        let a = analyze_writes(Engine::Postgres, "SELECT 1");
        assert!(!a.writes);
        assert!(a.dangers.is_empty());

        let a = analyze_writes(Engine::Postgres, "INSERT INTO t VALUES (1)");
        assert!(a.writes);
        assert!(a.dangers.is_empty());
    }

    #[test]
    fn finds_dangers_in_unparsable_text() {
        let a = analyze_writes(Engine::SqlServer, "DELETE FROM t OPTION (MAXDOP 1) garbage garbage(");
        assert!(a.writes);
        assert!(!a.parsed);
        assert_eq!(a.dangers, vec!["DELETE without WHERE"]);
    }
}
