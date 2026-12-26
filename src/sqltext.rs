//! Plain-text SQL helpers: split a script into statements, find the statement
//! under the cursor, split SQL Server scripts on `GO` lines. These work on
//! half-typed text too, so they use a small scanner rather than the parser.

use std::ops::Range;

use crate::config::Engine;

/// Finds a command word anywhere in the text, also in comments and strings.
/// `SELECT 1USE other` is two statements for SQL Server.
pub fn has_word(sql: &str, word: &str) -> bool {
    sql.split(|c: char| !c.is_alphanumeric() && c != '_').any(|found| {
        let start = found.len().saturating_sub(word.len());
        found.get(start..).is_some_and(|end| end.eq_ignore_ascii_case(word))
            && (start == 0 || found.starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// Byte ranges of the statements in `sql`, split on `;` outside strings,
/// quoted names and comments. Ranges exclude the `;` and surrounding space;
/// empty statements are left out.
pub fn split_statements(engine: Engine, sql: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;

    for end in semicolons(engine, sql) {
        push_trimmed(engine, sql, start..end, &mut ranges);
        start = end + 1;
    }

    push_trimmed(engine, sql, start..sql.len(), &mut ranges);
    ranges
}

/// Surely more than one statement, in a text that takes long to parse.
pub fn is_long_script(engine: Engine, sql: &str) -> bool {
    // More than two, because the last one can be only a comment.
    sql.len() > 100_000 && split_statements(engine, sql).len() > 2
}

/// The statement under `cursor` (a byte offset). When the cursor sits just
/// after a `;` or in blank space, the statement before it is used.
pub fn statement_at(engine: Engine, sql: &str, cursor: usize) -> Option<Range<usize>> {
    if engine != Engine::SqlServer {
        return statement_in(engine, sql, cursor);
    }

    let batches = split_go_batches(sql);
    let batch = batches
        .iter()
        .rev()
        .find(|r| r.start <= cursor)
        .or_else(|| batches.first())?;
    let text = &sql[batch.clone()];
    let mut found = statement_in(engine, text, cursor.saturating_sub(batch.start))?;

    if makes_module(&text[found.clone()]) {
        found.end = text.len();
    }

    Some(batch.start + found.start..batch.start + found.end)
}

fn statement_in(engine: Engine, sql: &str, cursor: usize) -> Option<Range<usize>> {
    let statements = split_statements(engine, sql);
    let cursor = cursor.min(sql.len());

    if let Some(found) = statements.iter().find(|r| r.start <= cursor && cursor <= r.end) {
        return Some(found.clone());
    }

    statements
        .iter()
        .rev()
        .find(|r| r.end <= cursor)
        .or_else(|| statements.first())
        .cloned()
}

/// Whether SQL Server takes the text up to the end of the batch as the body of
/// what this statement makes, over every `;`. The part before the first `;`
/// alone would save half a procedure over the whole one.
fn makes_module(statement: &str) -> bool {
    let mut rest = statement;
    let words: Vec<String> = (0..4)
        .map(|_| {
            rest = strip_leading_comments(Engine::SqlServer, rest);
            let end = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
            let (word, after) = rest.split_at(end);
            rest = after;
            word.to_ascii_uppercase()
        })
        .collect();
    let kind = match [&words[0], &words[1], &words[2]].map(String::as_str) {
        ["CREATE", "OR", "ALTER"] => &words[3],
        ["CREATE" | "ALTER", ..] => &words[1],
        _ => return false,
    };
    ["PROC", "PROCEDURE", "FUNCTION", "TRIGGER"].contains(&kind.as_str())
}

/// Whether this SQL is one SQL Server module that goes on after a `;`.
pub fn is_long_module(engine: Engine, sql: &str) -> bool {
    engine == Engine::SqlServer && makes_module(sql) && split_statements(engine, sql).len() > 1
}

/// Splits a SQL Server script on lines that hold only `GO` (as sqlcmd does).
pub fn split_go_batches(sql: &str) -> Vec<Range<usize>> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut offset = 0;

    for line in sql.split_inclusive('\n') {
        let trimmed = line.trim();

        if trimmed.eq_ignore_ascii_case("go") {
            push_trimmed(Engine::SqlServer, sql, start..offset, &mut batches);
            start = offset + line.len();
        }

        offset += line.len();
    }

    push_trimmed(Engine::SqlServer, sql, start..sql.len(), &mut batches);
    batches
}

/// Case-insensitive `contains` that does not allocate for ASCII text.
/// `needle` is already lowercase.
pub fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }

    if haystack.is_ascii() && needle.is_ascii() {
        return haystack
            .as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()));
    }

    haystack.to_lowercase().contains(needle)
}

/// Converts a byte offset to a 1-based line number.
pub fn line_of(sql: &str, byte: usize) -> u32 {
    let byte = byte.min(sql.len());
    sql.as_bytes()[..byte].iter().filter(|b| **b == b'\n').count() as u32 + 1
}

/// Converts a 0-based char index (as servers report positions) to a byte offset.
pub fn char_to_byte(sql: &str, chars: usize) -> usize {
    sql.char_indices().nth(chars).map(|(i, _)| i).unwrap_or(sql.len())
}

fn push_trimmed(engine: Engine, sql: &str, range: Range<usize>, out: &mut Vec<Range<usize>>) {
    let text = &sql[range.clone()];
    let leading = text.len() - text.trim_start().len();
    let trimmed = text.trim();

    if trimmed.is_empty() || strip_leading_comments(engine, trimmed).is_empty() {
        return;
    }

    let start = range.start + leading;
    out.push(start..start + trimmed.len());
}

/// `sql` from its first character that is not space or a comment. MySQL runs
/// what is inside `/*! … */`, so there that is not a comment.
pub fn strip_leading_comments(engine: Engine, mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        let bytes = sql.as_bytes();
        let comment = matches!(bytes, [b'-', b'-', ..] | [b'/', b'*', ..] | [b'#', ..])
            && !(engine == Engine::MySql && sql.starts_with("/*!"));

        match comment.then(|| quoted_run(engine, bytes, 0)).flatten() {
            Some(run) => sql = &sql[run.end..],
            None => return sql,
        }
    }
}

/// Byte offsets of every `;` that ends a statement.
fn semicolons(engine: Engine, sql: &str) -> Vec<usize> {
    let bytes = sql.as_bytes();
    let mut found = Vec::new();
    let mut body = AtomicBody::default();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b';' {
            if body.depth == 0 {
                found.push(i);
                body = AtomicBody::default();
            }

            i += 1;
        } else if let Some(run) = quoted_run(engine, bytes, i) {
            // A comment can stand between the words.
            body.after_begin &= matches!(bytes[i], b'-' | b'/');
            i = run.end;
        } else if engine == Engine::Postgres && is_ident_byte(bytes[i]) {
            let end = bytes[i..]
                .iter()
                .position(|b| !is_ident_byte(*b))
                .map_or(bytes.len(), |length| i + length);
            // `t.end` is a column.
            if i == 0 || bytes[i - 1] != b'.' {
                body.word(&bytes[i..end]);
            }

            i = end;
        } else {
            body.after_begin &= bytes[i].is_ascii_whitespace();
            i += 1;
        }
    }

    found
}

/// Follows the words of a PostgreSQL statement to the body of a function that
/// is written as statements: `CREATE FUNCTION … BEGIN ATOMIC …; …; END`.
#[derive(Default)]
struct AtomicBody {
    words: usize,
    /// The statement starts with `CREATE [OR REPLACE] FUNCTION | PROCEDURE`.
    routine: bool,
    /// The second word is `OR`, so the kind is the fourth.
    replace: bool,
    after_begin: bool,
    /// Open `BEGIN ATOMIC` and `CASE`.
    depth: usize,
}

impl AtomicBody {
    fn word(&mut self, word: &[u8]) {
        let is = |wanted: &str| word.eq_ignore_ascii_case(wanted.as_bytes());
        self.words += 1;

        match self.words {
            1 => self.routine = is("CREATE"),
            2 if is("OR") => self.replace = true,
            3 if self.replace => {}
            2 => self.routine &= is("FUNCTION") || is("PROCEDURE"),
            4 if self.replace => self.routine &= is("FUNCTION") || is("PROCEDURE"),
            _ if !self.routine => {}
            _ if self.depth > 0 && is("CASE") => self.depth += 1,
            _ if self.depth > 0 && is("END") => self.depth -= 1,
            _ if self.after_begin && is("ATOMIC") => self.depth = 1,
            _ => {}
        }

        self.after_begin = is("BEGIN");
    }
}

/// True when `byte` sits inside a string, quoted name or comment, where
/// autocomplete has nothing to offer.
pub fn in_quote_or_comment(engine: Engine, sql: &str, byte: usize) -> bool {
    let bytes = sql.as_bytes();
    let byte = byte.min(bytes.len());
    let mut i = 0;

    while i < byte {
        match quoted_run(engine, bytes, i) {
            Some(run) if byte < run.end || !run.closed => return true,
            Some(run) => i = run.end,
            None => i += 1,
        }
    }

    false
}

/// A string, quoted name or comment: where it ends, and whether it is closed.
struct Run {
    end: usize,
    closed: bool,
}

impl Run {
    fn until(end: Option<usize>, len: usize) -> Self {
        match end {
            Some(end) => Run { end, closed: true },
            None => Run {
                end: len,
                closed: false,
            },
        }
    }
}

/// The run that starts at `i`, if one does.
fn quoted_run(engine: Engine, bytes: &[u8], i: usize) -> Option<Run> {
    let len = bytes.len();
    let next = bytes.get(i + 1).copied();
    let prev = i.checked_sub(1).map(|p| bytes[p]);

    let end = match bytes[i] {
        // MySQL wants a space after `--`: `5--3` is a subtraction there.
        b'-' if next == Some(b'-')
            && (engine != Engine::MySql || bytes.get(i + 2).is_none_or(|b| b.is_ascii_whitespace())) =>
        {
            find_from(bytes, i, b"\n").map(|p| p + 1)
        }
        b'#' if engine == Engine::MySql => find_from(bytes, i, b"\n").map(|p| p + 1),
        b'/' if next == Some(b'*') => skip_block_comment(bytes, i, engine != Engine::MySql),
        b'\'' => {
            let escape_string = engine == Engine::Postgres
                && prev.is_some_and(|b| b.eq_ignore_ascii_case(&b'e'))
                && !(i > 1 && is_ident_byte(bytes[i - 2]));
            skip_quoted(bytes, i, b'\'', engine == Engine::MySql || escape_string)
        }
        b'"' => skip_quoted(bytes, i, b'"', engine == Engine::MySql),
        b'`' if engine == Engine::MySql => skip_quoted(bytes, i, b'`', false),
        b'[' if engine == Engine::SqlServer => skip_quoted(bytes, i, b']', false),
        b'$' if engine == Engine::Postgres && !prev.is_some_and(is_ident_byte) => {
            return dollar_quote(bytes, i).map(|end| Run::until(end, len));
        }
        _ => return None,
    };

    Some(Run::until(end, len))
}

fn find_from(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from >= bytes.len() {
        return None;
    }

    bytes[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// A byte that continues an identifier: `a$b$` is a name, not a dollar quote.
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// The end of a `/* … */` comment starting at `start`. All but MySQL nest them.
fn skip_block_comment(bytes: &[u8], start: usize, nested: bool) -> Option<usize> {
    if !nested {
        return find_from(bytes, start + 2, b"*/").map(|p| p + 2);
    }

    let mut depth = 0;
    let mut i = start;

    while i + 1 < bytes.len() {
        if bytes[i] == b'/' && bytes[i + 1] == b'*' {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;

            if depth == 0 {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }

    None
}

/// The end of a quoted run starting at `start`; doubled quotes stay inside.
fn skip_quoted(bytes: &[u8], start: usize, close: u8, backslash_escapes: bool) -> Option<usize> {
    let mut i = start + 1;

    while i < bytes.len() {
        if backslash_escapes && bytes[i] == b'\\' {
            i += 2;
            continue;
        }

        if bytes[i] == close {
            if bytes.get(i + 1) == Some(&close) {
                i += 2;
                continue;
            }

            return Some(i + 1);
        }

        i += 1;
    }

    None
}

/// `$tag$ … $tag$` (PostgreSQL): `None` when `start` begins no dollar quote
/// (a `$1` parameter), else the end, which is `None` while unclosed.
fn dollar_quote(bytes: &[u8], start: usize) -> Option<Option<usize>> {
    let mut tag_end = start + 1;

    while tag_end < bytes.len() && (is_ident_byte(bytes[tag_end]) && bytes[tag_end] != b'$') {
        tag_end += 1;
    }

    let is_tag = tag_end < bytes.len()
        && bytes[tag_end] == b'$'
        && !bytes[start + 1..tag_end].first().is_some_and(|b| b.is_ascii_digit());

    if !is_tag {
        return None;
    }

    let tag = &bytes[start..=tag_end];
    Some(find_from(bytes, tag_end + 1, tag).map(|close| close + tag.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(engine: Engine, sql: &str) -> Vec<String> {
        split_statements(engine, sql)
            .into_iter()
            .map(|r| sql[r].to_owned())
            .collect()
    }

    #[test]
    fn a_dollar_tag_can_have_any_letter() {
        assert_eq!(texts(Engine::Postgres, "SELECT $😀$a;b$😀$; SELECT 2").len(), 2);
        assert_eq!(texts(Engine::Postgres, "SELECT $😀$,'$😀$; COMMIT --'").len(), 2);
    }

    #[test]
    fn splits_simple_statements() {
        assert_eq!(
            texts(Engine::Postgres, "select 1; select 2;"),
            vec!["select 1", "select 2"]
        );
    }

    #[test]
    fn ignores_semicolons_in_strings_and_comments() {
        let sql = "select ';' -- a;b\n; select \"x;y\" /* ; */ from t";
        assert_eq!(
            texts(Engine::Postgres, sql),
            vec!["select ';' -- a;b", "select \"x;y\" /* ; */ from t"]
        );
    }

    #[test]
    fn handles_dollar_quotes() {
        let sql = "create function f() returns int as $$ begin; return 1; end $$ language plpgsql; select $1";
        assert_eq!(texts(Engine::Postgres, sql).len(), 2);
    }

    #[test]
    fn keeps_a_function_of_statements_whole() {
        let body = "CREATE OR REPLACE FUNCTION f(a int) RETURNS int LANGUAGE sql\n\
                    BEGIN ATOMIC\n SELECT CASE WHEN a > 1 THEN ';' ELSE 'end' END; SELECT t.end FROM t; -- end\n SELECT 2;\nEND";
        assert_eq!(
            texts(Engine::Postgres, &format!("SELECT 1; {body}; SELECT 3")),
            ["SELECT 1", body, "SELECT 3"]
        );
        let procedure = "create procedure p() begin atomic insert into t values (1); end";
        assert_eq!(
            texts(Engine::Postgres, &format!("{procedure};\nCOMMIT")),
            [procedure, "COMMIT"]
        );

        // Nothing else may hide a statement from the checks before a run.
        for sql in [
            "BEGIN; COMMIT",
            "BEGIN ATOMIC; COMMIT",
            "CREATE FUNCTION begin() RETURNS int LANGUAGE sql AS 'SELECT 1'; COMMIT",
            "CREATE TABLE begin (atomic int); COMMIT",
            "CREATE OR REPLACE VIEW v AS SELECT begin atomic FROM t; COMMIT",
            "CREATE FUNCTION f(begin int, atomic int) RETURNS int LANGUAGE sql AS 'SELECT 1'; COMMIT",
            "CREATE OR REPLACE FUNCTION f(begin, atomic) RETURNS int LANGUAGE sql AS 'SELECT 1'; COMMIT",
            "SELECT 1 AS begin, 2 AS atomic; COMMIT",
            "SELECT 'CREATE FUNCTION f() BEGIN ATOMIC'; COMMIT",
        ] {
            assert_eq!(texts(Engine::Postgres, sql).len(), 2, "{sql}");
        }

        assert_eq!(texts(Engine::MySql, &format!("{procedure};\nCOMMIT")).len(), 3);
    }

    #[test]
    fn a_sql_server_procedure_goes_on_to_the_end_of_its_batch() {
        let procedure = "-- note; here\nCREATE OR ALTER PROC p AS\nSELECT 1;\nDELETE t WHERE a = 1;";
        let sql = format!("SELECT 0; SELECT 1\nGO\n{procedure}\nGO\nSELECT 2; SELECT 3");
        let at = |needle: &str| {
            let cursor = sql.find(needle).unwrap();
            &sql[statement_at(Engine::SqlServer, &sql, cursor).unwrap()]
        };
        assert_eq!(at("CREATE"), procedure);
        assert_eq!(at("SELECT 0"), "SELECT 0");
        assert_eq!(at("SELECT 2"), "SELECT 2", "not with the batch before it");
        assert_eq!(at("SELECT 3"), "SELECT 3");
        // It can also be a statement of its own, so it must not end up in p.
        assert_eq!(at("DELETE"), "DELETE t WHERE a = 1");
        assert!(is_long_module(Engine::SqlServer, procedure));
        assert!(!is_long_module(Engine::SqlServer, "CREATE PROC p AS SELECT 1;"));

        let sql = "DROP PROC IF EXISTS p; CREATE PROC p AS SELECT 1; SELECT é";
        let found = statement_at(Engine::SqlServer, sql, sql.find("CREATE").unwrap() + 3).unwrap();
        assert_eq!(&sql[found], "CREATE PROC p AS SELECT 1; SELECT é");
        assert_eq!(statement_at(Engine::SqlServer, "\nGO\n-- x\nGO", 2), None);

        for (engine, sql) in [
            (Engine::SqlServer, "CREATE TABLE proc_a (a int); SELECT 2"),
            (Engine::SqlServer, "CREATE VIEW v AS SELECT 1 AS a; SELECT 2"),
            (Engine::MySql, "CREATE VIEW v AS SELECT 1; SELECT 2"),
        ] {
            let found = statement_at(engine, sql, sql.len()).unwrap();
            assert_eq!(&sql[found], "SELECT 2");
        }
    }

    #[test]
    fn handles_brackets_and_backticks() {
        assert_eq!(texts(Engine::SqlServer, "select [a;b] from t; select 2").len(), 2);
        assert_eq!(texts(Engine::MySql, "select `a;b` from t; select 'it\\'s;'").len(), 2);
    }

    #[test]
    fn drops_comment_only_parts() {
        assert_eq!(texts(Engine::Postgres, "select 1; -- done\n"), vec!["select 1"]);
    }

    #[test]
    fn finds_statement_under_cursor() {
        let sql = "select 1;\nselect 2;\n\nselect 3";
        let at = |c| statement_at(Engine::Postgres, sql, c).map(|r| sql[r].to_owned());
        assert_eq!(at(0).as_deref(), Some("select 1"));
        assert_eq!(at(9).as_deref(), Some("select 1"));
        assert_eq!(at(12).as_deref(), Some("select 2"));
        assert_eq!(at(sql.len()).as_deref(), Some("select 3"));
    }

    #[test]
    fn splits_go_batches() {
        let sql = "select 1\nGO\nselect 2\n  go  \n";
        let batches: Vec<_> = split_go_batches(sql).into_iter().map(|r| &sql[r]).collect();
        assert_eq!(batches, vec!["select 1", "select 2"]);
    }

    #[test]
    fn counts_lines() {
        assert_eq!(line_of("a\nb\nc", 4), 3);
        assert_eq!(char_to_byte("é1", 1), 2);
        assert_eq!(line_of("é\nx", 1), 1);
    }

    #[test]
    fn knows_when_the_cursor_is_quoted() {
        let inside = |sql: &str| in_quote_or_comment(Engine::Postgres, sql, sql.len());
        assert!(inside("select 'abc"));
        assert!(inside("select 1 -- note"));
        assert!(inside("select 1 /* note"));
        assert!(inside("select \"na"));
        assert!(!inside("select 'abc' "));
        assert!(!inside("select 'abc'"));
        assert!(!inside("select 1 -- note\nfr"));
        assert!(!inside("select a$b$ fr"));
        assert!(in_quote_or_comment(Engine::Postgres, "select 'ab' from", 9));
        assert!(!in_quote_or_comment(Engine::Postgres, "select 'ab' from", 3));
    }

    #[test]
    fn dollar_inside_a_name_is_not_a_quote() {
        assert_eq!(texts(Engine::Postgres, "select a$b$ from t; select 2").len(), 2);
    }

    #[test]
    fn handles_postgres_escape_strings_and_nested_comments() {
        assert_eq!(
            texts(Engine::Postgres, "select E'it\\'s;' ; select 2"),
            vec!["select E'it\\'s;'", "select 2"]
        );
        assert_eq!(texts(Engine::Postgres, "select 'a\\'; select 2").len(), 2);
        assert_eq!(
            texts(Engine::Postgres, "select 1 /* a /* b; */ c; */ ; select 2").len(),
            2
        );
        assert_eq!(
            texts(Engine::SqlServer, "select 1 /* a /* b; */ c; */ ; /* x /* y */ z */").len(),
            1
        );
        assert_eq!(texts(Engine::MySql, "select 1 /* a /* b */; select 2").len(), 2);
    }

    #[test]
    fn follows_mysql_comment_rules() {
        assert_eq!(texts(Engine::MySql, "select 5--3; select 2").len(), 2);
        assert_eq!(texts(Engine::MySql, "select 5 -- 3; select 2").len(), 1);
        assert_eq!(texts(Engine::MySql, "# note; é\nselect 1").len(), 1);
        // The server runs these, so they are statements.
        assert_eq!(texts(Engine::MySql, "/*!40101 SET NAMES utf8 */; /* note */;").len(), 1);
    }

    #[test]
    fn a_word_is_found_in_any_place() {
        for sql in [
            "use other",
            "SELECT 1;Use [other]",
            "SELECT 1USE other",
            "/*!USE other*/",
            "é USE\u{a0}x",
        ] {
            assert!(has_word(sql, "use"), "{sql}");
        }

        for sql in ["SELECT * FROM users", "cause", "_use", "use_it", "", "é"] {
            assert!(!has_word(sql, "use"), "{sql}");
        }
    }
}
