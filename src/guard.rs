//! The read-only guard (layer 1) and the danger check for writes.
//!
//! Read-only: every statement must be a plain query, and text the parser
//! cannot read is refused (fail closed).

use std::ops::ControlFlow;

use sqlparser::ast::{SetExpr, Statement, Visit, Visitor};
use sqlparser::dialect::{Dialect, MsSqlDialect, MySqlDialect, PostgreSqlDialect};
use sqlparser::keywords::Keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer, Whitespace};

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
        // First, because its message says what to change.
        check_code(engine, batch).map_err(|reason| format!("Read-only connection: {reason}"))?;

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
    const ONE: &str = "Only one query at a time can be saved to a file.";

    // Every run asks this, and the window waits for the answer.
    if sqltext::is_long_script(engine, sql) {
        return Err(ONE.into());
    }

    check_read_only(engine, sql).map_err(|reason| {
        reason
            .strip_prefix("Read-only connection: ")
            .map_or(reason.clone(), |rest| {
                format!("Only a query that reads can be saved to a file: {rest}")
            })
    })?;
    let batches = batches(engine, sql);
    let one = batches.len() == 1 && parse(engine, batches[0]).is_ok_and(|statements| statements.len() == 1);

    if one { Ok(()) } else { Err(ONE.into()) }
}

/// What a statement that has a plan starts with.
const PLANNED: &[&str] = &[
    "SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "MERGE", "TABLE", "VALUES",
];

/// What a T-SQL batch with plans can start with besides.
const PLANNED_TSQL: &[&str] = &["DECLARE", "SET", "IF", "WHILE", "BEGIN"];

/// Refused in the text of a plan although the server only compiles it: these
/// have no plan, or none without running something first.
const NOT_PLANNED_TSQL: &[&str] = &[
    "ALTER",
    "BACKUP",
    "CHECKPOINT",
    "COMMIT",
    "CREATE",
    "DBCC",
    "DENY",
    "DROP",
    "EXEC",
    "EXECUTE",
    "GRANT",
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
    "UPDATETEXT",
    "WAITFOR",
    "WRITETEXT",
];

/// MySQL calls these while it plans, for example in a derived table, and a
/// read-only transaction does not stop them.
const ACTS_WHILE_PLANNING: &[&str] = &[
    "GET_LOCK",
    "RELEASE_LOCK",
    "RELEASE_ALL_LOCKS",
    "SLEEP",
    "BENCHMARK",
    "LOAD_FILE",
    "WAIT_FOR_EXECUTED_GTID_SET",
    "SOURCE_POS_WAIT",
    "MASTER_POS_WAIT",
];

/// The functions that belong to MySQL whichever way they are written. Both
/// lists come from asking MySQL 8.4 and 9.5 for each word they know: for one of
/// these they do not answer that the function does not exist. Functions that only
/// 9.x has, such as `vector_dim`, are not here: on 8.4 they can be the user's.
#[rustfmt::skip]
pub const MYSQL_FUNCTIONS: &[&str] = &[
    "abs", "acos", "addtime", "aes_decrypt", "aes_encrypt", "any_value", "asin", "atan", "atan2", "benchmark",
    "bin", "bin_to_uuid", "bit_count", "bit_length", "ceil", "ceiling", "char_length", "character_length",
    "coercibility", "compress", "concat", "concat_ws", "connection_id", "conv", "convert_tz", "cos", "cot",
    "crc32", "current_role", "date_format", "datediff", "dayname", "dayofmonth", "dayofweek", "dayofyear",
    "degrees", "elt", "exp", "export_set", "extractvalue", "field", "find_in_set", "floor", "format_bytes",
    "format_pico_time", "found_rows", "from_base64", "from_days", "from_unixtime", "get_lock", "greatest",
    "gtid_subset", "gtid_subtract", "hex", "icu_version", "ifnull", "inet6_aton", "inet6_ntoa", "inet_aton",
    "inet_ntoa", "instr", "is_free_lock", "is_ipv4", "is_ipv4_compat", "is_ipv4_mapped", "is_ipv6",
    "is_used_lock", "is_uuid", "isnull", "json_array", "json_array_append", "json_array_insert",
    "json_contains", "json_contains_path", "json_depth", "json_extract", "json_insert", "json_keys",
    "json_length", "json_merge", "json_merge_patch", "json_merge_preserve", "json_object", "json_overlaps",
    "json_pretty", "json_quote", "json_remove", "json_replace", "json_schema_valid",
    "json_schema_validation_report", "json_search", "json_set", "json_storage_free", "json_storage_size",
    "json_type", "json_unquote", "json_valid", "last_day", "last_insert_id", "lcase", "least", "length", "ln",
    "load_file", "locate", "log", "log10", "log2", "lower", "lpad", "ltrim", "make_set", "makedate",
    "maketime", "master_pos_wait", "mbrcontains", "mbrcoveredby", "mbrcovers", "mbrdisjoint", "mbrequals",
    "mbrintersects", "mbroverlaps", "mbrtouches", "mbrwithin", "md5", "monthname", "name_const", "nullif",
    "oct", "octet_length", "ord", "period_add", "period_diff", "pi", "pow", "power", "ps_current_thread_id",
    "ps_thread_id", "quote", "radians", "rand", "random_bytes", "regexp_instr", "regexp_like",
    "regexp_replace", "regexp_substr", "release_all_locks", "release_lock", "reverse", "roles_graphml",
    "round", "rpad", "rtrim", "sec_to_time", "sha", "sha1", "sha2", "sign", "sin", "sleep", "soundex",
    "source_pos_wait", "space", "sqrt", "st_area", "st_asbinary", "st_asgeojson", "st_astext", "st_aswkb",
    "st_aswkt", "st_buffer", "st_buffer_strategy", "st_centroid", "st_contains", "st_convexhull",
    "st_crosses", "st_difference", "st_dimension", "st_disjoint", "st_distance", "st_distance_sphere",
    "st_endpoint", "st_envelope", "st_equals", "st_exteriorring", "st_frechetdistance", "st_geohash",
    "st_geomcollfromtext", "st_geomcollfromtxt", "st_geomcollfromwkb", "st_geometrycollectionfromtext",
    "st_geometrycollectionfromwkb", "st_geometryfromtext", "st_geometryfromwkb", "st_geometryn",
    "st_geometrytype", "st_geomfromgeojson", "st_geomfromtext", "st_geomfromwkb", "st_hausdorffdistance",
    "st_interiorringn", "st_intersection", "st_intersects", "st_isclosed", "st_isempty", "st_issimple",
    "st_isvalid", "st_latfromgeohash", "st_latitude", "st_length", "st_linefromtext", "st_linefromwkb",
    "st_lineinterpolatepoint", "st_lineinterpolatepoints", "st_linestringfromtext", "st_linestringfromwkb",
    "st_longfromgeohash", "st_longitude", "st_makeenvelope", "st_mlinefromtext", "st_mlinefromwkb",
    "st_mpointfromtext", "st_mpointfromwkb", "st_mpolyfromtext", "st_mpolyfromwkb",
    "st_multilinestringfromtext", "st_multilinestringfromwkb", "st_multipointfromtext",
    "st_multipointfromwkb", "st_multipolygonfromtext", "st_multipolygonfromwkb", "st_numgeometries",
    "st_numinteriorring", "st_numinteriorrings", "st_numpoints", "st_overlaps", "st_pointatdistance",
    "st_pointfromgeohash", "st_pointfromtext", "st_pointfromwkb", "st_pointn", "st_polyfromtext",
    "st_polyfromwkb", "st_polygonfromtext", "st_polygonfromwkb", "st_simplify", "st_srid", "st_startpoint",
    "st_swapxy", "st_symdifference", "st_touches", "st_transform", "st_union", "st_validate", "st_within",
    "st_x", "st_y", "statement_digest", "statement_digest_text", "str_to_date", "strcmp", "substring_index",
    "subtime", "tan", "time_format", "time_to_sec", "timediff", "to_base64", "to_days", "to_seconds", "ucase",
    "uncompress", "uncompressed_length", "unhex", "unix_timestamp", "updatexml", "upper", "uuid",
    "uuid_short", "uuid_to_bin", "validate_password_strength", "version", "wait_for_executed_gtid_set",
    "weekday", "weekofyear", "yearweek",
];

/// Other words before a bracket that are no call of a stored function, if they
/// are not quoted.
#[rustfmt::skip]
pub const MYSQL_WORDS: &[&str] = &[
    "against", "all", "and", "any", "as", "ascii", "avg", "between", "bigint", "binary", "bit", "blob", "by",
    "case", "char", "character", "charset", "coalesce", "collation", "columns", "convert", "cross",
    "cume_dist", "current_date", "current_time", "current_timestamp", "current_user", "database", "date",
    "datetime", "day", "dec", "decimal", "default", "dense_rank", "distinct", "distinctrow", "div", "double",
    "else", "escape", "except", "exists", "first_value", "fixed", "float", "for", "force", "format", "from",
    "geomcollection", "geometrycollection", "get_format", "grouping", "having", "high_priority", "hour", "if",
    "ignore", "in", "index", "insert", "int", "integer", "intersect", "interval", "is", "join", "json_table",
    "json_value", "key", "lag", "last_value", "lateral", "lead", "left", "like", "limit", "linestring",
    "localtime", "localtimestamp", "match", "mediumint", "microsecond", "minute", "mod", "month",
    "multilinestring", "multipoint", "multipolygon", "natural", "nchar", "not", "nth_value", "ntile",
    "numeric", "nvarchar", "of", "offset", "on", "or", "over", "partition", "percent_rank", "point",
    "polygon", "quarter", "rank", "real", "regexp", "repeat", "replace", "right", "rlike", "rollup", "row",
    "row_count", "row_number", "schema", "second", "select", "set", "smallint", "some", "sounds",
    "sql_big_result", "sql_buffer_result", "sql_calc_found_rows", "sql_no_cache", "sql_small_result",
    "sql_tsi_day", "sql_tsi_hour", "sql_tsi_minute", "sql_tsi_month", "sql_tsi_quarter", "sql_tsi_second",
    "sql_tsi_week", "sql_tsi_year", "straight_join", "text", "then", "time", "timestamp", "timestampadd",
    "timestampdiff", "tinyint", "truncate", "union", "use", "user", "using", "utc_date", "utc_time",
    "utc_timestamp", "value", "values", "varbinary", "varchar", "week", "weight_string", "when", "where",
    "with", "xor", "year",
];

/// The same, but `count (1)` with a space can call a stored function.
#[rustfmt::skip]
pub const MYSQL_WORDS_WITHOUT_SPACE: &[&str] = &[
    "adddate", "bit_and", "bit_or", "bit_xor", "cast", "count", "curdate", "curtime", "date_add", "date_sub",
    "extract", "group_concat", "json_arrayagg", "json_objectagg", "max", "mid", "min", "now", "position",
    "session_user", "st_collect", "std", "stddev", "stddev_pop", "stddev_samp", "subdate", "substr",
    "substring", "sum", "sysdate", "system_user", "trim", "var_pop", "var_samp", "variance",
];

/// Checks that the server can be asked for the plan of `sql` without running
/// it. `Err` holds the reason to show the user.
pub fn check_plan(engine: Engine, sql: &str, read_only: bool) -> Result<(), String> {
    const NOTHING: &str = "There is no statement here.";
    const ONE: &str = "Only one statement at a time can have a plan. Select one of them.";

    let batches = batches(engine, sql);
    let batch = match batches.as_slice() {
        [] => return Err(NOTHING.into()),
        [batch] => *batch,
        _ => return Err("Only one batch at a time can have a plan. Select the text between two GO lines.".into()),
    };
    let tokens = Tokenizer::new(dialect(engine).as_ref(), batch)
        .tokenize()
        .map_err(|e| format!("DBFinch could not read this statement, so it was not sent ({e})."))?;

    check_ends(engine, batch, &tokens)?;

    // PostgreSQL gets a prepared statement, whatever it reads.
    if engine != Engine::Postgres {
        check_readable(engine, &tokens)?;
    }

    let all = tokens;
    let tokens: Vec<&Token> = all
        .iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect();

    let first = tokens
        .iter()
        .find(|token| !matches!(token, Token::LParen | Token::SemiColon));

    let first = match first {
        None => return Err(NOTHING.into()),
        Some(token) => bare_word(token).unwrap_or_else(|| token.to_string()),
    };

    if matches!(first.as_str(), "EXPLAIN" | "DESCRIBE" | "DESC") {
        return Err(format!("Run it as it is, or remove {first} to see the plan here."));
    }

    let planned = PLANNED.contains(&first.as_str())
        || (engine == Engine::SqlServer && PLANNED_TSQL.contains(&first.as_str()))
        || (engine == Engine::MySql && first == "REPLACE");

    if !planned {
        return Err(format!(
            "{first} has no plan here. Only queries, INSERT, UPDATE, DELETE and MERGE do."
        ));
    }

    if read_only {
        check_read_only(engine, sql)?;
    }

    match engine {
        Engine::SqlServer => check_plan_tsql(&tokens),
        // The server takes only one statement; this is for the message.
        Engine::Postgres => match parse(engine, batch) {
            Ok(statements) if statements.len() > 1 => Err(ONE.into()),
            _ => Ok(()),
        },
        Engine::MySql => {
            check_plan_mysql(batch, &tokens)?;
            let statements = parse(engine, batch)
                .map_err(|e| format!("DBFinch could not read this statement, so it was not sent ({e})."))?;

            if statements.len() == 1 {
                check_calls_mysql(&all)
            } else {
                Err(ONE.into())
            }
        }
    }
}

/// Refuses text where the start of a string or comment, or a `;`, is in what the
/// tokenizer takes for an operator, a name or a number. It does that in
/// `1 >--'`, and loses the character after `&>`. The server does not, so all that
/// follows can mean something else there.
fn check_code(engine: Engine, sql: &str) -> Result<(), String> {
    let tokens = Tokenizer::new(dialect(engine).as_ref(), sql)
        .tokenize_with_location()
        .map_err(|e| format!("DBFinch could not read this statement, so it was not sent ({e})."))?;
    let mut code = String::new();
    let mut chars = sql.chars();
    let (mut line, mut column) = (1, 1);

    // The tokens follow each other without a gap.
    for (index, TokenWithSpan { token, .. }) in tokens.iter().enumerate() {
        let next = tokens.get(index + 1).map(|next| next.span.start);
        let start = code.len();

        while next.is_none_or(|next| (line, column) != (next.line, next.column)) {
            let Some(c) = chars.next() else { break };
            code.push(c);

            if c == '\n' {
                (line, column) = (line + 1, 1);
            } else {
                column += 1;
            }
        }

        let ends_itself = match token {
            Token::Word(word) => word.quote_style.is_some(),
            Token::SemiColon
            | Token::Whitespace(_)
            | Token::SingleQuotedString(_)
            | Token::DoubleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::HexStringLiteral(_) => true,
            Token::AmpersandRightAngleBracket if !code[start..].trim_end().ends_with("&>") => {
                return Err("Put a space after &>, so that DBFinch can read this statement.".into());
            }
            // PostgreSQL has only numbers there. `$é$` starts a text for it.
            Token::Placeholder(name) if engine == Engine::Postgres => {
                if name.len() == 1 || !name[1..].chars().all(|c| c.is_ascii_digit()) {
                    return Err(format!("DBFinch could not read {name}, so the statement was not sent."));
                }

                false
            }
            _ => false,
        };

        if ends_itself {
            code.truncate(start);
            code.push(' ');
        }
    }

    // MySQL takes `5--3` for two signs. `check_ends` looks at the others.
    let starts: &[&str] = match engine {
        Engine::MySql => &["'", "\"", "`", ";", "/*", "#"],
        _ => &["'", "\"", ";", "/*", "--"],
    };

    match starts.iter().find(|start| code.contains(**start)) {
        Some(start) => Err(format!(
            "Put a space before {start} where it follows an operator or a name. It can be read in two ways."
        )),
        None => Ok(()),
    }
}

const LONE: &str = "DBFinch could not read a name with # or @, so the statement was not sent.";

/// Refuses a name or a `--` comment that ends somewhere else for the server than
/// for the tokenizer: the end of the statement can hide in it. For the comment,
/// the tokenizer knows only a line feed.
fn check_ends(engine: Engine, sql: &str, tokens: &[Token]) -> Result<(), String> {
    check_code(engine, sql)?;

    // After # and @ it takes the next character, whatever that is. A name can
    // have all of the characters that are not ASCII, but not on SQL Server.
    let strict = engine == Engine::SqlServer;
    let lone = |token: &Token| match token {
        Token::Word(word) => {
            word.quote_style.is_none()
                && word
                    .value
                    .contains(|c: char| !c.is_alphanumeric() && !"_@#$".contains(c) && (strict || c.is_ascii()))
        }
        _ => false,
    };

    if tokens.iter().any(lone) {
        return Err(LONE.into());
    }

    if engine == Engine::MySql {
        // After these characters, only one of them takes `--` for a comment.
        let unclear = |c: char| !matches!(c, ' ' | '\t' | '\r' | '\n') && (c.is_whitespace() || c.is_control());

        // Also the second of three signs can start one.
        let mut rests = (0..sql.len()).filter_map(|at| sql.get(at..)?.strip_prefix("--"));

        if rests.any(|rest| rest.starts_with(unclear)) {
            return Err("Put a normal space after --. What is there now can be read in two ways.".into());
        }

        return Ok(());
    }

    let hides = |token: &Token| match token {
        Token::Whitespace(Whitespace::SingleLineComment { comment, .. }) => {
            comment.trim_end_matches(['\r', '\n']).contains('\r')
        }
        _ => false,
    };

    if tokens.iter().any(hides) {
        return Err(
            "A comment has an old line end (CR) in it, and what follows would run. Start a new line there.".into(),
        );
    }

    Ok(())
}

/// Refuses text that the server can split in another way than the tokenizer:
/// a statement can hide there. `SELECT $1DELETE FROM t` deletes all rows.
fn check_readable(engine: Engine, tokens: &[Token]) -> Result<(), String> {
    if let Some(text) = tokens.windows(2).find_map(|pair| glued(&pair[0], &pair[1])) {
        return Err(format!(
            "Put a space after the number in {text}. It can be read in two ways."
        ));
    }

    if engine != Engine::SqlServer {
        return Ok(());
    }

    for token in tokens {
        // A lone # is a name there, and the tokenizer can take it for a part of
        // an operator.
        if matches!(
            token,
            Token::Sharp
                | Token::HashMinus
                | Token::HashArrow
                | Token::HashLongArrow
                | Token::AtSign
                | Token::AtAt
                | Token::AtArrow
                | Token::AtQuestion
        ) {
            return Err(LONE.into());
        }

        // T-SQL has no X'…': it is a column with an alias, and `\\` ends nothing.
        if let Token::HexStringLiteral(text) = token
            && !text.chars().all(|c| c.is_ascii_hexdigit() || c == '_')
        {
            return Err("DBFinch could not read a text after x, so the statement was not sent.".into());
        }

        // No name starts with a digit there: `$1.5eSET` ends with a SET too.
        if let Some(word) = bare_word(token).filter(|word| word.starts_with(|c: char| c.is_ascii_digit())) {
            return Err(format!("DBFinch could not read {word}, so the statement was not sent."));
        }
    }

    Ok(())
}

/// Whether a name can mean another table after this text: `USE` changes the
/// database, and a temporary table of MySQL hides the real one. Both end with
/// the connection. PostgreSQL has neither for a name with its schema.
pub fn may_move_names(engine: Engine, sql: &str) -> bool {
    let words: &[&str] = match engine {
        Engine::Postgres => return false,
        Engine::SqlServer => &["use"],
        // PREPARE can take the statement from a string.
        Engine::MySql => &["use", "temporary", "prepare"],
    };

    // One statement that only reads can have the word, such as `USE INDEX`.
    if !words.iter().any(|word| sqltext::has_word(sql, word)) || check_export(engine, sql).is_ok() {
        return false;
    }

    // In a string or a comment it does nothing, if both are sure to be one.
    let unclear = sql.contains('\\') || sql.contains("/*!") || sql.contains("/*M!");
    let Ok(tokens) = Tokenizer::new(dialect(engine).as_ref(), sql).tokenize() else {
        return true;
    };

    unclear
        || check_ends(engine, sql, &tokens).is_err()
        || check_readable(engine, &tokens).is_err()
        || tokens
            .iter()
            .filter_map(bare_word)
            .any(|found| words.iter().any(|word| found.eq_ignore_ascii_case(word)))
}

/// A number and a word without a space between them. SQL Server reads
/// `1eSET` as `1e SET` and `$1SET` as `$1 SET`, and the tokenizer does not.
fn glued(token: &Token, next: &Token) -> Option<String> {
    const COLUMNS: &[&str] = &[
        "$ACTION",
        "$IDENTITY",
        "$ROWGUID",
        "$PARTITION",
        "$NODE_ID",
        "$EDGE_ID",
        "$FROM_ID",
        "$TO_ID",
    ];

    match (token, next) {
        (Token::Number(number, _), Token::Word(word)) if word.quote_style.is_none() => {
            Some(format!("{number}{}", word.value))
        }
        // `$1.5` is money, and the parser takes `$1$ … $1$` for a text.
        (Token::Placeholder(number), Token::Word(word)) if word.quote_style.is_none() => {
            Some(format!("{number}{}", word.value))
        }
        (Token::DollarQuotedString(text), _) | (_, Token::DollarQuotedString(text)) => Some(text.to_string()),
        (Token::Placeholder(text), _) | (_, Token::Placeholder(text)) => {
            let odd = text.starts_with('$')
                && text.contains(char::is_alphabetic)
                && !COLUMNS.contains(&text.to_ascii_uppercase().as_str());
            odd.then(|| text.clone())
        }
        _ => None,
    }
}

/// An unquoted word in upper case.
fn bare_word(token: &Token) -> Option<String> {
    match token {
        Token::Word(word) if word.quote_style.is_none() => Some(word.value.to_ascii_uppercase()),
        _ => None,
    }
}

/// SQL Server compiles the batch and runs nothing. But options such as
/// QUOTED_IDENTIFIER and PARSEONLY change the session while it is only read,
/// so `SET` may only assign. The parser cannot tell for all texts.
fn check_plan_tsql(tokens: &[&Token]) -> Result<(), String> {
    for (index, token) in tokens.iter().enumerate() {
        let Some(word) = bare_word(token) else { continue };
        let next = tokens.get(index + 1).copied();
        let next_word = next.and_then(bare_word).unwrap_or_default();

        let refused = NOT_PLANNED_TSQL.contains(&word.as_str())
            || (word == "BEGIN" && matches!(next_word.as_str(), "TRAN" | "TRANSACTION" | "DISTRIBUTED"))
            || (word == "BULK" && next_word == "INSERT")
            || (word == "UPDATE" && next_word == "STATISTICS");

        if refused {
            return Err(format!(
                "{word} has no plan here. Only queries, INSERT, UPDATE, DELETE and MERGE do."
            ));
        }

        if word == "SET" && !assigns(&tokens[index + 1..]) {
            return Err(format!(
                "SET {next_word} is not possible here: it would change the session. Select only the query."
            ));
        }
    }

    Ok(())
}

/// Whether what follows `SET` is `@name`, or a name and `=`, `+=` or `.`.
fn assigns(after: &[&Token]) -> bool {
    let Some(Token::Word(name)) = after.first() else {
        return false;
    };

    if name.quote_style.is_none() && name.value.starts_with('@') {
        return true;
    }

    match after.get(1) {
        Some(Token::Eq | Token::Period) => true,
        Some(
            Token::Plus
            | Token::Minus
            | Token::Mul
            | Token::Div
            | Token::Mod
            | Token::Ampersand
            | Token::Pipe
            | Token::Caret,
        ) => after.get(2) == Some(&&Token::Eq),
        _ => false,
    }
}

fn check_plan_mysql(sql: &str, tokens: &[&Token]) -> Result<(), String> {
    // The server runs what is inside these comments; the parser may not see it.
    if sql.contains("/*!") || sql.contains("/*M!") {
        return Err("A plan is not possible with executable comments (/*! … */).".into());
    }

    for (index, token) in tokens.iter().enumerate() {
        // With ANSI_QUOTES, a name can be in double quotes too.
        let name = match token {
            Token::Assignment => {
                return Err(
                    "A plan is not possible with :=, because MySQL can set the variable while it plans.".into(),
                );
            }
            Token::Word(word) => word.value.to_ascii_uppercase(),
            Token::DoubleQuotedString(text) => text.to_ascii_uppercase(),
            _ => continue,
        };

        if tokens.get(index + 1) != Some(&&Token::LParen) {
            continue;
        }

        if ACTS_WHILE_PLANNING.contains(&name.as_str())
            || (name == "LAST_INSERT_ID" && !is_harmless_argument(tokens, index + 2))
        {
            return Err(format!(
                "A plan is not possible with {name}, because MySQL can call it while it plans."
            ));
        }
    }

    Ok(())
}

/// MySQL can run a stored or loadable function while it plans, and what that does
/// to a MyISAM table, a lock or a setting is not undone. The server does not list
/// all of them for every user, so any name that is not MySQL's own is refused.
fn check_calls_mysql(tokens: &[Token]) -> Result<(), String> {
    // The index of the token before `at`, without spaces and comments.
    let before = |at: usize| (0..at).rev().find(|&i| !matches!(tokens[i], Token::Whitespace(_)));
    let after = |at: usize| (at + 1..tokens.len()).find(|&i| !matches!(tokens[i], Token::Whitespace(_)));

    for (bracket, token) in tokens.iter().enumerate() {
        if *token != Token::LParen {
            continue;
        }

        let Some(mut start) = before(bracket) else { continue };
        let (name, quoted) = match &tokens[start] {
            Token::Word(word) => (word.value.clone(), word.quote_style.is_some()),
            // A name with ANSI_QUOTES.
            Token::DoubleQuotedString(text) => (text.clone(), true),
            Token::Placeholder(text) => (text.clone(), true),
            _ => continue,
        };
        let lower = name.to_ascii_lowercase();
        let is_one_of = |names: &[&str]| names.contains(&lower.as_str());
        let mut qualified = false;

        // `database.name`
        while let Some(period) = before(start).filter(|&i| tokens[i] == Token::Period) {
            qualified = true;
            start = before(period).unwrap_or(period);

            if start == period {
                break;
            }
        }

        if !qualified && (is_one_of(MYSQL_FUNCTIONS) || (!quoted && is_one_of(MYSQL_WORDS))) {
            continue;
        }

        let spaced = !qualified && !quoted && is_one_of(MYSQL_WORDS_WITHOUT_SPACE);

        if spaced && matches!(tokens[bracket - 1], Token::Word(_)) {
            continue;
        }

        // A list of columns: `INSERT INTO t (a)`, `(SELECT 1) AS t (a)`.
        let previous = before(start).map(|i| &tokens[i]);
        let mut words = (0..start).rev().filter(|&i| !matches!(tokens[i], Token::Whitespace(_)));
        let mut word = || words.next().and_then(|i| bare_word(&tokens[i])).unwrap_or_default();
        // Not after SELECT, which can have a priority too.
        let has_priority = matches!(word().as_str(), "LOW_PRIORITY" | "HIGH_PRIORITY" | "DELAYED")
            && matches!(word().as_str(), "INSERT" | "REPLACE");
        let names_a_table = has_priority
            || previous.is_some_and(|token| {
                *token == Token::RParen
                    || bare_word(token)
                        .is_some_and(|word| matches!(word.as_str(), "INTO" | "INSERT" | "REPLACE" | "IGNORE" | "AS"))
            });

        // `WITH t (a) AS (`
        let names_a_query = || {
            let end = closing_bracket(tokens, bracket)?;
            let word = after(end).filter(|&i| bare_word(&tokens[i]).as_deref() == Some("AS"))?;
            after(word).filter(|&i| tokens[i] == Token::LParen)
        };

        if names_a_table || names_a_query().is_some() {
            continue;
        }

        return Err(if spaced {
            format!("Remove the space after {name}. With it, MySQL can take {name} for a stored function.")
        } else {
            format!(
                "A plan is not possible with {name}(…), because DBFinch does not know it as one of \
                 MySQL's own functions. MySQL can run others while it plans."
            )
        });
    }

    Ok(())
}

/// The index of the bracket that closes the one at `open`.
fn closing_bracket(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0;

    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => continue,
        }

        if depth == 0 {
            return Some(index);
        }
    }

    None
}

/// Whether the call whose argument starts at `at` has none, or a column name
/// such as `t.id` after `ON DUPLICATE KEY UPDATE`: `id = LAST_INSERT_ID(id)` is
/// common there and does nothing in a plan.
fn is_harmless_argument(tokens: &[&Token], at: usize) -> bool {
    let (before, after) = tokens.split_at(at);

    if after.first() == Some(&&Token::RParen) {
        return true;
    }

    let updates = ["ON", "DUPLICATE", "KEY", "UPDATE"];
    let updates = before.windows(4).any(|four| {
        let words = four.iter().map(|token| bare_word(token).unwrap_or_default());
        words.eq(updates)
    });
    // Words with a value of their own, and not that of a column.
    const VALUES: &[Keyword] = &[
        Keyword::TRUE,
        Keyword::FALSE,
        Keyword::NULL,
        Keyword::DEFAULT,
        Keyword::CURRENT_DATE,
        Keyword::CURRENT_TIME,
        Keyword::CURRENT_TIMESTAMP,
        Keyword::CURRENT_USER,
        Keyword::LOCALTIME,
        Keyword::LOCALTIMESTAMP,
    ];
    const OTHER_VALUES: &[&str] = &["UTC_DATE", "UTC_TIME", "UTC_TIMESTAMP"];
    let part_of_name = |token: &Token| match token {
        Token::Word(word) => {
            let value = VALUES.contains(&word.keyword)
                || OTHER_VALUES.iter().any(|other| word.value.eq_ignore_ascii_case(other));
            word.quote_style.is_some() || !value
        }
        _ => *token == Token::Period,
    };
    let end = after.iter().find(|token| !part_of_name(token));
    updates && end == Some(&&Token::RParen)
}

/// Whether the one statement in `sql` is a query, and not `WITH … DELETE`.
pub fn is_query(engine: Engine, sql: &str) -> bool {
    let written = |query: &sqlparser::ast::Query| {
        matches!(
            query.body.as_ref(),
            SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_)
        )
    };

    parse(engine, sql)
        .is_ok_and(|statements| matches!(statements.as_slice(), [Statement::Query(query)] if !written(query)))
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

    // Two readers must agree on where statements end.
    if sqltext::split_statements(engine, sql).len() > statements.len() {
        return Err(
            "Read-only connection: DBFinch could not tell where each statement ends, so nothing was run.".into(),
        );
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

    let unread = |reason| format!("Read-only connection: {reason}");
    check_ends(engine, sql, &tokens).map_err(unread)?;

    // The others take a second statement only after a `;`.
    if engine == Engine::SqlServer {
        check_readable(engine, &tokens).map_err(unread)?;
    }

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
    fn a_long_text_is_exported_only_if_it_is_one_query() {
        for engine in [Engine::MySql, Engine::Postgres, Engine::SqlServer] {
            let one = format!("SELECT id FROM a WHERE name = '{};é'", "x;".repeat(60_000));
            assert!(!sqltext::is_long_script(engine, &one));
            assert_eq!(check_export(engine, &one), Ok(()));
            assert_eq!(check_export(engine, &format!("{one};\n-- done")), Ok(()));
            assert_eq!(crate::export::source_table(engine, &one).as_deref(), Some("a"));

            for script in [format!("{one};{one};{one}"), "SELECT 1; ".repeat(20_000)] {
                assert!(sqltext::is_long_script(engine, &script));
                assert!(check_export(engine, &script).is_err());
                assert_eq!(crate::export::source_table(engine, &script), None);
            }
        }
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
    fn a_statement_cannot_hide_behind_a_number() {
        for number in ["$1", "$1.5", "1e", "1.5e", "$1.5e", "1", "1.", "$1e"] {
            for rest in ["DELETE FROM t", "TRUNCATE TABLE t", "SHUTDOWN", "USE other"] {
                let sql = format!("SELECT {number}{rest}");
                assert!(!allowed(Engine::SqlServer, &sql), "{sql}");
                assert!(check_export(Engine::SqlServer, &sql).is_err(), "{sql}");
                assert!(analyze_writes(Engine::SqlServer, &sql).writes, "{sql}");
            }

            assert!(may_move_names(Engine::SqlServer, &format!("SELECT {number}USE other")));
        }

        // SQL Server 2022 deletes the rows with each of these.
        for sql in [
            "SELECT 1 #;DELETE FROM t",
            "SELECT 1 #\tDELETE FROM t",
            "SELECT 1 #\nDELETE FROM t",
            "SELECT 1 # DELETE FROM t",
            "SELECT 1 AS #\nDELETE FROM t",
            "SELECT 1 #--/*\nDELETE FROM t --*/ 2",
            "SELECT 1 ##\tDELETE FROM t",
            "SELECT 1 a#\tDELETE FROM t",
            "SELECT $\tDELETE FROM t",
            "SELECT 1 -- a\rDELETE FROM t",
            "SELECT 1 /* /* */ */ DELETE FROM t",
            "SELECT 'a\\' DELETE FROM t --'",
            "SELECT \"a\\\" FROM (SELECT 1 [a\\]) x DELETE FROM t --\"",
            "SELECT 1 [a]]b] DELETE FROM t",
        ] {
            assert!(!allowed(Engine::SqlServer, sql), "{sql}");
            assert!(analyze_writes(Engine::SqlServer, sql).writes, "{sql}");
        }

        assert!(!allowed(Engine::Postgres, "SELECT 1 -- a\r; DELETE FROM t"));
        assert!(!allowed(Engine::MySql, "SELECT 1 --\u{a0}; DELETE FROM t"));
        assert!(!allowed(Engine::MySql, "SELECT @;DELETE FROM t"));

        // PostgreSQL and MySQL delete the rows with these.
        for sql in [
            "SELECT 1 >--'\n0; COMMIT; DELETE FROM t --'",
            "SELECT 1 >/*'*/ 0; COMMIT; DELETE FROM t --'",
            "SELECT 1 <>--'\n0; DELETE FROM t --'",
            "SELECT 1 >--'\n0 AS a INTO copy --'",
            "SELECT int4range(1,2) &>'empty'; COMMIT; DELETE FROM t --'",
            "SELECT a &>E'\\''; DELETE FROM t --'",
            "SELECT a &>;DELETE FROM t",
            "SELECT $😀$,'$😀$; COMMIT; DELETE FROM t --'",
            "SELECT $e\u{301}$,'$e\u{301}$ INTO copy --'",
            "SELECT $😀$,'$😀$ INTO copy --'",
            "SELECT $\u{301}$,'$\u{301}$, pg_terminate_backend(1) --'",
            // The second string still has the backslash rules of the first.
            "SELECT E'a'\n'\\' , '; COMMIT; DELETE FROM t --'",
        ] {
            assert!(!allowed(Engine::Postgres, sql), "{sql}");
            assert!(analyze_writes(Engine::Postgres, sql).writes, "{sql}");
        }

        assert!(!allowed(Engine::MySql, "SELECT @#'\n; COMMIT; DELETE FROM t #'"));
        assert!(!allowed(
            Engine::MySql,
            "SELECT 1 ---\u{a0} FROM (SELECT 1 `\u{a0}`) x INTO OUTFILE '/tmp/x'\n 2"
        ));
        assert!(may_move_names(Engine::MySql, "SELECT @#'\n; USE other #'"));

        for engine in [Engine::Postgres, Engine::MySql] {
            for sql in [
                "SELECT 金額（税込）, 売上・利益, ที่อยู่ FROM t",
                "SELECT cafe\u{301} AS 😀, a>'b', a<>'b;c', 5-3, a/b FROM t -- it's; fine\nWHERE b='--' ;",
            ] {
                assert!(allowed(engine, sql), "{sql}");
                assert!(check_plan(engine, sql, true).is_ok(), "{sql}");
            }
        }

        for sql in [
            "SELECT a->>'b', a->'c', a#>>'{x,y}', a #- '{x}', a@>'{\"b\": 1}', a <@ b, a ? 'k', a @? '$.a', a || 'x' FROM t",
            "SELECT r &> s, r &>\n'[1,2)', r && '[1,2)', a ~* 'x', a !~* 'y', a::text, @ -5, 5 # 3, $1, $$it's; --$$ FROM t",
            "SELECT E'it\\'s; --', U&'x', \"a;b\", 1>-1 /* a; 'b /* c */ */ FROM t",
        ] {
            assert!(allowed(Engine::Postgres, sql), "{sql}");
        }

        assert!(allowed(
            Engine::MySql,
            "SELECT `a;b`, \"it's; #\", 'it\\'s; --', 5--3, a->>'$.b', @a:=1, x'ab', _utf8'é' FROM t # it's; fine\n"
        ));
        assert!(allowed(
            Engine::MySql,
            "SELECT @a, @@version, @@session.sql_mode, a$b FROM `x y`"
        ));

        for engine in ALL {
            assert!(allowed(engine, "-- one\r\nSELECT 1 -- two\r\n, 2 -- three\r\n"));
        }

        for sql in [
            "SELECT $node_id, name FROM Person",
            "SELECT * FROM #t JOIN ##g ON a# = @@SPID",
            "SELECT $1, $1.5, $1 AS a, 1e5, 1.5e-3, 0x1F, a1e, [1e] FROM t",
            "SELECT TOP 10 * FROM t WHERE price > $5.00",
            "SELECT $IDENTITY, $ROWGUID FROM t",
        ] {
            assert_eq!(check_read_only(Engine::SqlServer, sql), Ok(()), "{sql}");
        }
    }

    #[test]
    fn finds_what_can_move_a_name() {
        for sql in [
            "USE other",
            "SELECT 1; use other",
            "/*!USE other*/",
            "UPDATE t SET a = 'x\\'; USE other -- '",
            "CREATE TEMPORARY TABLE users AS SELECT 1",
        ] {
            assert!(may_move_names(Engine::MySql, sql), "{sql}");
        }

        assert!(may_move_names(Engine::SqlServer, "SELECT 1 USE other"));
        assert!(may_move_names(Engine::SqlServer, "SELECT 'not closed USE other"));

        for engine in ALL {
            for sql in [
                "UPDATE users SET name = 'do not use' WHERE id = 1",
                "-- use with care\nDELETE FROM users WHERE id = 1",
                "UPDATE users SET a = 1",
            ] {
                assert!(!may_move_names(engine, sql), "{engine:?} {sql}");
            }
        }

        assert!(!may_move_names(
            Engine::MySql,
            "SELECT * FROM users USE INDEX (a) WHERE id = 1"
        ));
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

    fn plan(engine: Engine, sql: &str) -> Result<(), String> {
        check_plan(engine, sql, false)
    }

    #[test]
    fn plans_queries_and_writes() {
        for engine in ALL {
            for sql in [
                "SELECT 1",
                "-- one\n/* two */ select a from t where b = 'x; DELETE FROM t';",
                "(SELECT 1) UNION (SELECT 2)",
                "WITH x AS (SELECT 1 AS a) SELECT a FROM x",
                "SELECT 'é日本' AS a",
                "INSERT INTO t (a) VALUES (1)",
                "UPDATE t SET a = 1, b = 2 WHERE c = 3",
                "DELETE FROM t",
            ] {
                assert_eq!(plan(engine, sql), Ok(()), "{engine:?}: {sql}");
            }

            for sql in ["", "  ", "-- nothing", "/* nothing */", ";"] {
                assert_eq!(plan(engine, sql), Err("There is no statement here.".into()), "{sql}");
            }

            for sql in ["EXPLAIN SELECT 1", "explain analyze DELETE FROM t"] {
                assert!(plan(engine, sql).unwrap_err().contains("remove EXPLAIN"), "{sql}");
            }

            for sql in [
                "CREATE TABLE x (a int)",
                "DROP TABLE t",
                "CALL p()",
                "EXEC p",
                "sp_who",
                "BEGIN TRANSACTION",
                "COMMIT",
                "TRUNCATE TABLE t",
                "'a'",
            ] {
                assert!(
                    plan(engine, sql).unwrap_err().contains("has no plan here"),
                    "{engine:?}: {sql}"
                );
            }
        }

        assert_eq!(plan(Engine::MySql, "REPLACE INTO t VALUES (1)"), Ok(()));
        assert_eq!(plan(Engine::MySql, "INSERT IGNORE INTO t SELECT * FROM u"), Ok(()));
        assert_eq!(
            plan(Engine::MySql, "DELETE c FROM c JOIN o ON o.c = c.id WHERE o.a = 3"),
            Ok(())
        );
        assert_eq!(plan(Engine::MySql, "WITH x AS (SELECT 1 AS a) DELETE FROM t"), Ok(()));
        assert!(plan(Engine::Postgres, "SET x = 1").is_err());
        assert!(plan(Engine::MySql, "SET @x = 1").is_err());
    }

    #[test]
    fn plans_are_for_one_statement() {
        for engine in [Engine::Postgres, Engine::MySql] {
            let two = plan(engine, "SELECT 1; DELETE FROM t").unwrap_err();
            assert!(two.contains("one statement"), "{two}");
        }

        assert_eq!(plan(Engine::SqlServer, "SELECT 1; DELETE FROM t"), Ok(()));
        assert_eq!(plan(Engine::SqlServer, "SELECT 1\nGO\n"), Ok(()));
        assert!(
            plan(Engine::SqlServer, "SELECT 1\nGO\nSELECT 2")
                .unwrap_err()
                .contains("one batch")
        );
    }

    #[test]
    fn plans_of_writes_need_a_writable_connection() {
        for engine in ALL {
            let write = check_plan(engine, "DELETE FROM t WHERE a = 1", true).unwrap_err();
            assert!(write.starts_with("Read-only connection: "), "{write}");
            assert_eq!(check_plan(engine, "SELECT 1", true), Ok(()));
            // The parser cannot read it.
            assert!(check_plan(engine, "SELECT a FROM t garbage garbage(", true).is_err());
        }

        assert!(check_plan(Engine::SqlServer, "DECLARE @a int = 1; SELECT @a", true).is_err());
    }

    #[test]
    fn text_the_parser_cannot_read_has_no_plan_on_mysql() {
        let text = "SELECT a FROM t garbage garbage(";
        assert!(plan(Engine::MySql, text).unwrap_err().contains("not sent"));
        // These servers only compile it, whatever it is.
        assert_eq!(plan(Engine::Postgres, text), Ok(()));
        assert_eq!(plan(Engine::SqlServer, text), Ok(()));
    }

    #[test]
    fn plans_tsql_batches() {
        for sql in [
            "DECLARE @i int = 1 SELECT * FROM t WHERE a = @i",
            "DECLARE @i int; SET @i = 1; SET @i += 1; SELECT @i",
            "IF EXISTS (SELECT 1 FROM t) BEGIN SELECT 1 END ELSE UPDATE t SET a = 1",
            "UPDATE t SET a = 1 OPTION (MAXDOP 1)",
            "UPDATE t SET a += 1, b -= 2",
            "UPDATE x SET x.a = 1 FROM t x",
            "UPDATE t SET [a] = 1",
            "UPDATE t SET @v = a = a + 1",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1 WHEN NOT MATCHED THEN INSERT (a) VALUES (1);",
            "SELECT a FROM t OPTION (USE HINT ('FORCE_LEGACY_CARDINALITY_ESTIMATION'))",
            "SELECT [exec], a AS [set] FROM [drop]",
            "SELECT 1 /* SET NOCOUNT ON */ -- SET NOCOUNT ON",
        ] {
            assert_eq!(plan(Engine::SqlServer, sql), Ok(()), "{sql}");
        }

        for sql in [
            "SELECT 1; EXEC p",
            "INSERT INTO t EXEC p",
            "SELECT 1 SHUTDOWN",
            "BEGIN TRAN; DELETE FROM t; COMMIT",
            "UPDATE STATISTICS t",
            "SELECT 1; TRUNCATE TABLE t",
            "SELECT 1 WAITFOR DELAY '00:00:10'",
        ] {
            assert!(
                plan(Engine::SqlServer, sql).unwrap_err().contains("has no plan here"),
                "{sql}"
            );
        }
    }

    #[test]
    fn a_number_does_not_hide_the_word_behind_it() {
        for sql in [
            "SELECT 1eSET QUOTED_IDENTIFIER OFF",
            "SELECT $1SET QUOTED_IDENTIFIER OFF",
            "SELECT $SET QUOTED_IDENTIFIER OFF",
            "SELECT $1.5eSET QUOTED_IDENTIFIER OFF",
            "SELECT 1.5eSET PARSEONLY ON",
            "SELECT x'\\' FROM (SELECT 1 AS x) d SET FIPS_FLAGGER 'FULL' --'",
            "SELECT $1$SET QUOTED_IDENTIFIER OFF SELECT $1$",
            "SELECT $$SET QUOTED_IDENTIFIER OFF SELECT $$",
            "UPDATE t SET a = 1eSET QUOTED_IDENTIFIER OFF",
            "SELECT 1eEXEC p",
            "SELECT 1.SET QUOTED_IDENTIFIER OFF",
            "SELECT 0xSET QUOTED_IDENTIFIER OFF",
            "SELECT 1e+SET QUOTED_IDENTIFIER OFF",
            "SELECT 1LSET QUOTED_IDENTIFIER OFF",
            "SELECT £1SET QUOTED_IDENTIFIER OFF",
            "SELECT £SET QUOTED_IDENTIFIER OFF",
            "SELECT 'a'SET QUOTED_IDENTIFIER OFF",
        ] {
            assert!(plan(Engine::SqlServer, sql).is_err(), "{sql}");
        }

        for sql in [
            "SELECT $1, $1.5, 1e5, 1E-5, 0x1F, 2 AS a, a1, #t1.b FROM #t1",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE OUTPUT $action;",
        ] {
            assert_eq!(plan(Engine::SqlServer, sql), Ok(()), "{sql}");
        }
    }

    /// MySQL can run any function while it plans, except its own harmless ones.
    #[test]
    fn plans_only_with_the_functions_of_mysql() {
        for sql in [
            "SELECT h()",
            "SELECT id FROM t WHERE id IN (h (), 2)",
            "SELECT d.f(1)",
            "SELECT d . `upper` /* a */ (1)",
            "SELECT `x y`.`é`(1)",
            "SELECT \"h\"(1)",
            "SELECT 2h()",
            "SELECT `count`(1)",
            "SELECT `values`(1)",
            "SELECT count (1)",
            "SELECT count/**/(1)",
            "INSERT INTO t (id) VALUES (h())",
            "INSERT INTO t (id) SELECT h(id) FROM t",
            "WITH c (a) AS (SELECT h()) SELECT a FROM c",
            "SELECT HIGH_PRIORITY h()",
            "SELECT asynchronous_connection_failover_reset()",
            "SELECT LOW_PRIORITY h()",
            "SELECT 3--\u{a0} FROM t, (SELECT 1 AS `\u{a0}`) n WHERE id IN (h(), 2)\nLIMIT 5",
            "SELECT 1 --\u{1} '\n, h() -- '",
            "SELECT 1 --\u{b} '\n, h() -- '",
        ] {
            assert!(plan(Engine::MySql, sql).is_err(), "{sql}");
        }

        for sql in [
            "SELECT UPPER(a), upper (a), `upper`(a), COUNT(*), NOW(), IF(a, 1, 2), LEFT(a, 2) FROM t",
            "SELECT a FROM t WHERE a IN (1, 2) AND (b = 1 OR (c = 2)) AND EXISTS (SELECT 1)",
            "SELECT CAST(a AS DECIMAL(10, 2)), CAST(a AS CHAR (3)), CONVERT(a, CHAR(3)) FROM t",
            "SELECT AVG(a), avg (a), SHA(b), JSON_MERGE_PATCH(b, c), ST_AsWKT(d), CAST(b AS CHARACTER(3)) FROM t",
            "SELECT SQL_NO_CACHE (a) FROM t -- a note\nWHERE b = '--x' --\tanother",
            "INSERT LOW_PRIORITY h (id) VALUES (1)",
            "INSERT INTO h (id) VALUES (1), (2)",
            "INSERT INTO d . `h` (id) VALUES (1)",
            "INSERT IGNORE INTO h (id) VALUES (1) ON DUPLICATE KEY UPDATE id = VALUES(id)",
            "REPLACE INTO h (id) VALUES (1)",
            "WITH RECURSIVE h (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM h WHERE n < 5), g (n) AS (SELECT 1) SELECT * FROM h",
            "SELECT * FROM (SELECT 1, 2) AS h (a, b)",
            "SELECT SUM(a) OVER (PARTITION BY b ORDER BY c), ROW_NUMBER() OVER w FROM t WINDOW w AS (ORDER BY a)",
            "SELECT * FROM t USE INDEX (a) JOIN u USING (id)",
        ] {
            assert_eq!(plan(Engine::MySql, sql), Ok(()), "{sql}");
        }

        let message = plan(Engine::MySql, "SELECT count (1)").unwrap_err();
        assert!(message.starts_with("Remove the space after count"), "{message}");
    }

    /// QUOTED_IDENTIFIER and PARSEONLY take effect while the batch is read.
    #[test]
    fn a_plan_sets_only_variables_and_columns_sql_server() {
        for sql in [
            "SET QUOTED_IDENTIFIER OFF; SELECT 1",
            "SELECT 1 SET QUOTED_IDENTIFIER OFF",
            "SELECT 1; set parseonly on",
            "SET SHOWPLAN_XML OFF",
            "SET ANSI_NULLS, QUOTED_IDENTIFIER OFF SELECT 1",
            "SET ROWCOUNT 5 SELECT 1",
            "SET LOCK_TIMEOUT -1 SELECT 1",
            "SET TRANSACTION ISOLATION LEVEL SNAPSHOT SELECT 1",
            "SET IDENTITY_INSERT t ON",
            "UPDATE t SET a = 1 SET QUOTED_IDENTIFIER OFF",
            "UPDATE t SET a = 1 SET /* = */ QUOTED_IDENTIFIER OFF",
            "SELECT 1 /* /* */ */ SET QUOTED_IDENTIFIER OFF",
            "SELECT 1 SET",
        ] {
            assert!(
                plan(Engine::SqlServer, sql).unwrap_err().contains("change the session"),
                "{sql}"
            );
        }

        assert!(plan(Engine::SqlServer, "UPDATE STATISTICS t SET QUOTED_IDENTIFIER OFF").is_err());
    }

    /// MySQL calls these while it plans.
    #[test]
    fn refuses_plans_that_act_mysql() {
        for name in ACTS_WHILE_PLANNING {
            for call in [
                format!("{name}('x', 0)"),
                format!("{}('x', 0)", name.to_ascii_lowercase()),
                format!("`{name}`('x', 0)"),
                format!("\"{name}\"('x', 0)"),
                format!("{name} ('x', 0)"),
                format!("{name}/**/('x', 0)"),
            ] {
                let sql = format!("SELECT * FROM t, (SELECT {call} AS a) d");
                let refused = plan(Engine::MySql, &sql).unwrap_err();
                assert!(refused.contains(name), "{sql}: {refused}");
            }

            let column = format!("SELECT {name}, t.{name} FROM t WHERE b = '{name}(1)'");
            assert_eq!(plan(Engine::MySql, &column), Ok(()), "{column}");
        }

        for sql in [
            "SELECT * FROM t WHERE id = (@v := 2)",
            "SELECT 1 /*! INTO @v */",
            "SELECT 1 /*M! INTO @v */",
            "SELECT * FROM t, (SELECT LAST_INSERT_ID(99)) d",
            "INSERT INTO t (id) SELECT a FROM (SELECT LAST_INSERT_ID(TRUE) AS a) d",
            "INSERT INTO t (id) SELECT id FROM u WHERE a = LAST_INSERT_ID(id)",
            "INSERT INTO t (id) VALUES (1) ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(TRUE)",
            "INSERT INTO t (id) VALUES (1) ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(CURRENT_DATE)",
            "INSERT INTO t (id) VALUES (1) ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(utc_date)",
            "SELECT * FROM t, (SELECT LAST_INSERT_ID(a + 1) FROM u) d",
            "SELECT * FROM t, (SELECT LAST_INSERT_ID(-id) FROM u) d",
            "SELECT * FROM t, (SELECT LAST_INSERT_ID(id) FROM u) d",
        ] {
            assert!(plan(Engine::MySql, sql).unwrap_err().contains("not possible"), "{sql}");
        }

        for sql in [
            "SELECT ':=' AS a, LAST_INSERT_ID() AS b",
            "INSERT INTO t (id) VALUES (1) ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(id)",
            "INSERT INTO t (id) VALUES (1) ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(t.`id`)",
        ] {
            assert_eq!(plan(Engine::MySql, sql), Ok(()), "{sql}");
        }
    }

    #[test]
    fn tells_queries_from_writes() {
        for sql in [
            "SELECT 1",
            "WITH x AS (SELECT 1 AS a) SELECT a FROM x",
            "SELECT 1 UNION SELECT 2",
            "SELECT * FROM t FOR UPDATE",
        ] {
            assert!(is_query(Engine::MySql, sql), "{sql}");
        }

        for sql in [
            "DELETE FROM t",
            "INSERT INTO t SELECT 1",
            "REPLACE INTO t VALUES (1)",
            "WITH x AS (SELECT 1 AS a) DELETE FROM t",
            "WITH x AS (SELECT 1 AS a) UPDATE t SET a = 1",
            "SELECT 1; SELECT 2",
            "garbage",
        ] {
            assert!(!is_query(Engine::MySql, sql), "{sql}");
        }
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
