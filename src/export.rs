//! Copy formats for grid selections: TSV (pastes into Excel), CSV, JSON, INSERT.

use crate::config::Engine;
use crate::result::{CUT_MARK, ColKind, ColumnMeta, is_cut, is_shortened};

/// A rectangular selection: column metadata plus rows of cells.
pub struct Selection<'a> {
    pub columns: Vec<&'a ColumnMeta>,
    pub rows: Vec<Vec<Option<&'a str>>>,
}

pub(crate) fn push_cell(out: &mut String, value: &str, delimiter: char) {
    if value.contains([delimiter, '"', '\n', '\r']) {
        out.push('"');

        for (index, part) in value.split('"').enumerate() {
            if index > 0 {
                out.push_str("\"\"");
            }

            out.push_str(part);
        }

        out.push('"');
    } else {
        out.push_str(value);
    }
}

fn push_line<'a>(out: &mut String, cells: impl Iterator<Item = &'a str>, delimiter: char) {
    for (index, cell) in cells.enumerate() {
        if index > 0 {
            out.push(delimiter);
        }

        push_cell(out, cell, delimiter);
    }
}

/// NULL is written as an empty cell.
fn delimited(selection: &Selection, delimiter: char, header: bool) -> String {
    let mut out = String::new();

    if header {
        push_line(&mut out, selection.columns.iter().map(|c| c.name.as_str()), delimiter);
    }

    for (index, row) in selection.rows.iter().enumerate() {
        if header || index > 0 {
            out.push_str("\r\n");
        }

        push_line(&mut out, row.iter().map(|cell| cell.unwrap_or("")), delimiter);
    }

    out
}

/// Tab-separated values, which paste into Excel.
pub fn to_tsv(selection: &Selection, header: bool) -> String {
    delimited(selection, '\t', header)
}

/// Excel reads a file as UTF-8 only when it starts with this.
pub(crate) const FILE_MARK: char = '\u{feff}';

/// The text of a CSV file.
pub fn to_csv_file(selection: &Selection) -> String {
    format!("{FILE_MARK}{}\r\n", to_csv(selection))
}

/// Comma-separated values with a header row.
pub fn to_csv(selection: &Selection) -> String {
    delimited(selection, ',', true)
}

fn json_value(kind: ColKind, value: Option<&str>) -> serde_json::Value {
    let Some(value) = value else {
        return serde_json::Value::Null;
    };

    match kind {
        ColKind::Number => match json_number(value) {
            Some(number) => serde_json::Value::Number(number),
            None => serde_json::Value::String(value.to_owned()),
        },
        ColKind::Bool => match value {
            "1" | "true" | "t" => serde_json::Value::Bool(true),
            "0" | "false" | "f" => serde_json::Value::Bool(false),
            _ => serde_json::Value::String(value.to_owned()),
        },
        ColKind::Json => serde_json::from_str(value).unwrap_or_else(|_| serde_json::Value::String(value.to_owned())),
        _ => serde_json::Value::String(value.to_owned()),
    }
}

/// A JSON number only when it keeps every digit: `decimal(38, 2)` values
/// past f64 precision stay strings.
fn json_number(value: &str) -> Option<serde_json::Number> {
    if let Ok(n) = value.parse::<i64>() {
        return Some(n.into());
    }

    if let Ok(n) = value.parse::<u64>() {
        return Some(n.into());
    }

    let number = serde_json::Number::from_f64(value.parse::<f64>().ok()?)?;
    let trim = |text: &str| {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            text.to_owned()
        }
    };

    (trim(value) == trim(&number.to_string())).then_some(number)
}

/// Object keys for the columns; repeated names (`a.id, b.id`) get `_2`, `_3`.
fn unique_names(columns: &[&ColumnMeta]) -> Vec<String> {
    let mut names: Vec<String> = Vec::with_capacity(columns.len());

    for column in columns {
        let mut name = column.name.clone();
        let mut n = 1;

        while names.contains(&name) {
            n += 1;
            name = format!("{}_{n}", column.name);
        }

        names.push(name);
    }

    names
}

/// An array of objects, one per row.
pub fn to_json(selection: &Selection) -> String {
    let names = unique_names(&selection.columns);
    let rows: Vec<serde_json::Value> = selection
        .rows
        .iter()
        .map(|row| {
            let mut object = serde_json::Map::new();

            for ((column, name), cell) in selection.columns.iter().zip(&names).zip(row) {
                object.insert(name.clone(), json_value(column.kind, *cell));
            }

            serde_json::Value::Object(object)
        })
        .collect();
    serde_json::to_string_pretty(&rows).unwrap_or_default()
}

/// `column = value` for a cell as shown, or its opposite. `None` when the
/// cell holds only a preview of its value.
pub fn cell_condition(engine: Engine, column: &ColumnMeta, value: Option<&str>, matches: bool) -> Option<String> {
    let name = engine.quote_ident(&column.name);

    match value {
        None => Some(format!("{name} IS {}NULL", if matches { "" } else { "NOT " })),
        Some(value) if is_cut(value) || matches!(column.kind, ColKind::Binary | ColKind::Json) => None,
        Some(value) => {
            let literal = compared_literal(engine, column.kind, value);
            Some(if matches {
                format!("{name} = {literal}")
            } else {
                // `<>` alone would also hide the rows where it is NULL.
                format!("({name} <> {literal} OR {name} IS NULL)")
            })
        }
    }
}

/// The condition that finds the row a foreign key points to, from the columns
/// it refers to and the values as shown. `None` when a value is NULL or not
/// fully loaded, or when values of its type cannot be compared.
pub fn key_condition(engine: Engine, columns: &[(&str, ColKind, Option<&str>)]) -> Option<String> {
    let parts: Option<Vec<String>> = columns
        .iter()
        .map(|(name, kind, value)| {
            let value = value.filter(|value| !is_shortened(value) && *kind != ColKind::Json)?;

            // Anything else is not written as a value.
            if *kind == ColKind::Binary {
                let hex = value.strip_prefix("0x")?;

                if hex.len() % 2 != 0 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
            }

            let literal = compared_literal(engine, *kind, value);
            Some(format!("{} = {literal}", engine.quote_ident(name)))
        })
        .collect();
    parts.filter(|parts| !parts.is_empty()).map(|parts| parts.join(" AND "))
}

/// A value to compare a column with. PostgreSQL reads `1.1` as a more exact
/// number than a `real` column can hold, and `'1.1'` as one of its type.
fn compared_literal(engine: Engine, kind: ColKind, value: &str) -> String {
    let literal = sql_literal(engine, kind, Some(value));

    if engine == Engine::Postgres && kind == ColKind::Number && literal.contains(['.', 'e', 'E']) && literal == value {
        format!("'{literal}'")
    } else {
        literal
    }
}

fn sql_literal(engine: Engine, kind: ColKind, value: Option<&str>) -> String {
    let Some(value) = value else {
        return "NULL".to_owned();
    };

    match kind {
        ColKind::Number if value.parse::<f64>().is_ok_and(f64::is_finite) => return value.to_owned(),
        ColKind::Bool => match value {
            "0" | "1" => return value.to_owned(),
            "true" | "t" => return "TRUE".to_owned(),
            "false" | "f" => return "FALSE".to_owned(),
            _ => {}
        },
        // A `date` has no time and needs no change.
        ColKind::DateTime if engine == Engine::SqlServer && value.contains(' ') => {
            let value = crate::db::fixed_date_order(value);
            let value = value.as_deref();

            if let Some(value) = value {
                return format!("'{value}'");
            }
        }
        ColKind::Binary => {
            let hex = value
                .strip_prefix("0x")
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));

            return match (hex, engine) {
                (Some(hex), Engine::Postgres) => format!("'\\x{hex}'"),
                (Some(""), Engine::MySql) => "''".to_owned(),
                (Some(_), _) => value.to_owned(),
                // The grid holds only a preview of long binary values.
                (None, _) => format!("NULL /* binary value not copied: {value} */"),
            };
        }
        _ => {}
    }

    let (text, cut) = match value.strip_suffix(CUT_MARK) {
        Some(head) if is_cut(value) => (head, true),
        _ => (value, false),
    };
    let mut escaped = text.replace('\'', "''");

    if engine == Engine::MySql {
        escaped = escaped.replace('\\', "\\\\");
    }

    let prefix = if engine == Engine::SqlServer && !text.is_ascii() {
        "N"
    } else {
        ""
    };
    let note = if cut { " /* cut at 4 KB */" } else { "" };
    format!("{prefix}'{escaped}'{note}")
}

/// The table a result came from, when the SQL is one plain single-table SELECT.
pub fn source_table(engine: Engine, sql: &str) -> Option<String> {
    if crate::sqltext::is_long_script(engine, sql) {
        return None;
    }

    single_table(engine, sql, |_| true).map(|name| name.to_string())
}

/// Passes when each result row is one row of `table` under its own column
/// names, so a cell edit can go back to it. The text of a table tab can be
/// changed to read another table, group rows, or rename a column to look like
/// the key. The error is the note for the user.
pub fn shows_rows_of(engine: Engine, sql: &str, schema: &str, table: &str) -> Result<(), &'static str> {
    use sqlparser::ast::{Expr, GroupByExpr, SelectItem, TableFactor};

    const CHANGED: &str = "Read-only: the query was changed";

    let plain = |select: &sqlparser::ast::Select| {
        select.distinct.is_none()
            && matches!(&select.group_by, GroupByExpr::Expressions(by, _) if by.is_empty())
            && select.projection.iter().all(|item| {
                matches!(
                    item,
                    SelectItem::Wildcard(_)
                        | SelectItem::QualifiedWildcard(..)
                        | SelectItem::UnnamedExpr(Expr::Identifier(_) | Expr::CompoundIdentifier(_))
                )
            })
    };
    // MariaDB runs what is inside these comments, and it can be part of a name.
    if engine == Engine::MySql && (sql.contains("/*!") || sql.contains("/*M!")) {
        return Err(CHANGED);
    }

    // PostgreSQL reads a name without quotes in lower case. For other letters
    // than A to Z that depends on the encoding of the database.
    let is = |part: &sqlparser::ast::ObjectNamePart, name: &str| {
        part.as_ident().is_some_and(|ident| {
            if engine == Engine::Postgres && ident.quote_style.is_none() {
                ident.value.is_ascii() && ident.value.to_ascii_lowercase() == name
            } else {
                ident.value == name
            }
        })
    };

    // An alias can give the columns other names, a function can have the name of
    // a table, and an older version of a row is not the row. For SQL Server the
    // brackets hold a hint: a function cannot have the name of a table there.
    let own_rows = |from: &TableFactor| match from {
        TableFactor::Table {
            alias, args, version, ..
        } => {
            alias.as_ref().is_none_or(|alias| alias.columns.is_empty())
                && (args.is_none() || engine == Engine::SqlServer)
                && version.is_none()
        }
        _ => false,
    };
    let accept = |select: &sqlparser::ast::Select| plain(select) && own_rows(&select.from[0].relation);

    match single_table(engine, sql, accept).as_ref().map(|name| name.0.as_slice()) {
        // The server looks for the table in the schemas of the login, and may
        // find one of the same name there. MySQL has no schemas.
        Some([name]) if is(name, table) => {
            if engine == Engine::MySql {
                Ok(())
            } else {
                Err("Read-only: write the schema in front of the table to edit")
            }
        }
        // A third part names another database.
        Some([before, name]) if is(name, table) && is(before, schema) => Ok(()),
        _ => Err(CHANGED),
    }
}

fn single_table(
    engine: Engine,
    sql: &str,
    accept: impl Fn(&sqlparser::ast::Select) -> bool,
) -> Option<sqlparser::ast::ObjectName> {
    use sqlparser::ast::{SetExpr, Statement, TableFactor};

    let mut statements = sqlparser::parser::Parser::parse_sql(&*crate::guard::dialect(engine), sql).ok()?;
    let (Some(Statement::Query(query)), true) = (statements.pop(), statements.is_empty()) else {
        return None;
    };
    let SetExpr::Select(mut select) = *query.body else {
        return None;
    };

    // A CTE can take the table's name.
    if query.with.is_some() || select.from.len() != 1 || !accept(&select) {
        return None;
    }

    match select.from.remove(0) {
        from if !from.joins.is_empty() => None,
        from => match from.relation {
            TableFactor::Table { name, .. } => Some(name),
            _ => None,
        },
    }
}

/// One INSERT statement per row.
pub fn to_insert(selection: &Selection, engine: Engine, table: &str) -> String {
    let columns = selection
        .columns
        .iter()
        .map(|c| engine.quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");

    selection
        .rows
        .iter()
        .map(|row| {
            let values = selection
                .columns
                .iter()
                .zip(row)
                .map(|(column, cell)| sql_literal(engine, column.kind, *cell))
                .collect::<Vec<_>>()
                .join(", ");
            format!("INSERT INTO {table} ({columns}) VALUES ({values});")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Pretty-prints JSON text; `None` when it is not JSON.
pub fn pretty_json(text: &str) -> Option<String> {
    let trimmed = text.trim_start();

    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }

    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    serde_json::to_string_pretty(&value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns() -> Vec<ColumnMeta> {
        vec![
            ColumnMeta {
                name: "id".into(),
                type_name: "int".into(),
                kind: ColKind::Number,
            },
            ColumnMeta {
                name: "name".into(),
                type_name: "text".into(),
                kind: ColKind::Text,
            },
        ]
    }

    fn selection(columns: &[ColumnMeta]) -> Selection<'_> {
        Selection {
            columns: columns.iter().collect(),
            rows: vec![vec![Some("1"), Some("a\tb \"q\"")], vec![Some("2"), None]],
        }
    }

    #[test]
    fn tsv_quotes_tabs_and_quotes() {
        let columns = columns();
        let selection = selection(&columns);
        assert_eq!(to_tsv(&selection, false), "1\t\"a\tb \"\"q\"\"\"\r\n2\t");
        assert!(to_tsv(&selection, true).starts_with("id\tname\r\n1\t"));
    }

    #[test]
    fn csv_has_header() {
        let columns = columns();
        assert_eq!(to_csv(&selection(&columns)), "id,name\r\n1,\"a\tb \"\"q\"\"\"\r\n2,");
    }

    #[test]
    fn csv_files_open_in_excel() {
        let text = ColumnMeta {
            name: "a,b".into(),
            type_name: "text".into(),
            kind: ColKind::Text,
        };
        let sel = Selection {
            columns: vec![&text],
            rows: vec![
                vec![Some("line\r\nbreak")],
                vec![Some("")],
                vec![None],
                vec![Some("日本")],
            ],
        };
        assert_eq!(
            to_csv_file(&sel),
            "\u{feff}\"a,b\"\r\n\"line\r\nbreak\"\r\n\r\n\r\n日本\r\n"
        );
    }

    #[test]
    fn json_keeps_types() {
        let columns = columns();
        let json: serde_json::Value = serde_json::from_str(&to_json(&selection(&columns))).unwrap();
        assert_eq!(json[0]["id"], serde_json::json!(1));
        assert_eq!(json[1]["name"], serde_json::Value::Null);
    }

    #[test]
    fn a_key_condition_names_every_column() {
        use ColKind::{Bool, DateTime, Number, Text};
        let sql = |engine, columns: &[(&str, ColKind, Option<&str>)]| key_condition(engine, columns);

        assert_eq!(
            sql(Engine::Postgres, &[("id", Number, Some("5"))]).as_deref(),
            Some("\"id\" = 5")
        );
        assert_eq!(
            sql(Engine::Postgres, &[("id", Number, Some("1.1"))]).as_deref(),
            Some("\"id\" = '1.1'")
        );
        assert_eq!(
            sql(
                Engine::SqlServer,
                &[("a", Number, Some("-1.50")), ("b ]c", Text, Some("O'Brien"))]
            )
            .as_deref(),
            Some("[a] = -1.50 AND [b ]]c] = 'O''Brien'")
        );
        assert_eq!(
            sql(Engine::SqlServer, &[("a", Text, Some("Zoë"))]).as_deref(),
            Some("[a] = N'Zoë'")
        );
        assert_eq!(
            sql(Engine::MySql, &[("a`b", Text, Some("c:\\' OR 1=1 -- "))]).as_deref(),
            Some("`a``b` = 'c:\\\\'' OR 1=1 -- '")
        );
        assert_eq!(
            sql(
                Engine::Postgres,
                &[("a\"b", Bool, Some("true")), ("d", DateTime, Some("2026-01-02"))]
            )
            .as_deref(),
            Some("\"a\"\"b\" = TRUE AND \"d\" = '2026-01-02'")
        );
        // Text in a number column of a row that was edited stays a value.
        assert_eq!(
            sql(Engine::Postgres, &[("id", Number, Some("1 OR 1=1"))]).as_deref(),
            Some("\"id\" = '1 OR 1=1'")
        );
    }

    #[test]
    fn a_date_is_written_in_the_same_order_for_every_login() {
        let date = |engine, value| key_condition(engine, &[("d", ColKind::DateTime, Some(value))]).unwrap();
        let shown = "2026-01-02 03:04:05.12";
        assert_eq!(date(Engine::SqlServer, shown), "[d] = '2026-01-02T03:04:05.12'");
        assert_eq!(date(Engine::SqlServer, "2026-01-02"), "[d] = '2026-01-02'");
        assert_eq!(date(Engine::SqlServer, "03:04:05"), "[d] = '03:04:05'");
        assert_eq!(
            date(Engine::SqlServer, "2026-01-02 03:04:05 +02:00"),
            "[d] = '2026-01-02 03:04:05 +02:00'"
        );
        assert_eq!(date(Engine::Postgres, shown), "\"d\" = '2026-01-02 03:04:05.12'");
        assert_eq!(date(Engine::MySql, shown), "`d` = '2026-01-02 03:04:05.12'");
    }

    #[test]
    fn a_key_condition_needs_whole_values() {
        use ColKind::{Binary, Json, Number, Text};
        let long = crate::result::cut_long(&"é".repeat(5000)).into_owned();
        let key: Vec<u8> = (0..32).collect();
        let whole = crate::result::binary_preview(&key[..16]);
        let preview = crate::result::binary_preview(&[7; 33]);

        for (kind, value) in [
            (Number, None),
            (Text, Some(long.as_str())),
            (Binary, Some(preview.as_str())),
            (Binary, Some("0xABC")),
            (Binary, Some("typed by hand")),
            (Json, Some("{}")),
        ] {
            for engine in [Engine::SqlServer, Engine::Postgres, Engine::MySql] {
                assert_eq!(key_condition(engine, &[("a", kind, value)]), None, "{kind:?} {value:?}");
                assert_eq!(
                    key_condition(engine, &[("b", Number, Some("1")), ("a", kind, value)]),
                    None
                );
            }
        }

        assert_eq!(key_condition(Engine::Postgres, &[]), None);
        assert_eq!(
            key_condition(Engine::MySql, &[("a", Binary, Some(&whole))]),
            Some(format!("`a` = {whole}"))
        );
        assert_eq!(
            key_condition(Engine::Postgres, &[("a", Binary, Some(&whole))]),
            Some(format!("\"a\" = '\\x{}'", &whole[2..]))
        );
        let longest = crate::result::binary_preview(&key);
        assert!(key_condition(Engine::SqlServer, &[("a", Binary, Some(&longest))]).is_some());
    }

    #[test]
    fn insert_escapes_quotes() {
        let columns = columns();
        let sel = Selection {
            columns: columns.iter().collect(),
            rows: vec![vec![Some("1"), Some("O'Brien")], vec![Some("2"), None]],
        };
        assert_eq!(
            to_insert(&sel, Engine::SqlServer, "[dbo].[people]"),
            "INSERT INTO [dbo].[people] ([id], [name]) VALUES (1, 'O''Brien');\nINSERT INTO [dbo].[people] ([id], [name]) VALUES (2, NULL);"
        );
    }

    #[test]
    fn json_keeps_column_order() {
        let mut columns = columns();
        columns.reverse();
        let sel = Selection {
            columns: columns.iter().collect(),
            rows: vec![vec![Some("z"), Some("1")]],
        };
        assert!(to_json(&sel).find("\"name\"").unwrap() < to_json(&sel).find("\"id\"").unwrap());
    }

    #[test]
    fn insert_writes_booleans_bare() {
        let flag = ColumnMeta {
            name: "active".into(),
            type_name: "bit".into(),
            kind: ColKind::Bool,
        };
        let sel = Selection {
            columns: vec![&flag],
            rows: vec![vec![Some("1")], vec![Some("f")]],
        };
        assert_eq!(
            to_insert(&sel, Engine::Postgres, "t"),
            "INSERT INTO t (\"active\") VALUES (1);\nINSERT INTO t (\"active\") VALUES (FALSE);"
        );
    }

    #[test]
    fn insert_literals_follow_the_engine() {
        let text = ColumnMeta {
            name: "t".into(),
            type_name: "text".into(),
            kind: ColKind::Text,
        };
        let number = ColumnMeta {
            name: "n".into(),
            type_name: "float".into(),
            kind: ColKind::Number,
        };
        let binary = ColumnMeta {
            name: "b".into(),
            type_name: "varbinary".into(),
            kind: ColKind::Binary,
        };
        assert_eq!(
            sql_literal(Engine::MySql, text.kind, Some("C:\\temp\\")),
            "'C:\\\\temp\\\\'"
        );
        assert_eq!(sql_literal(Engine::Postgres, text.kind, Some("C:\\temp")), "'C:\\temp'");
        assert_eq!(sql_literal(Engine::SqlServer, text.kind, Some("日本")), "N'日本'");
        assert_eq!(sql_literal(Engine::SqlServer, text.kind, Some("plain")), "'plain'");
        assert_eq!(sql_literal(Engine::Postgres, number.kind, Some("NaN")), "'NaN'");
        assert_eq!(sql_literal(Engine::Postgres, number.kind, Some("inf")), "'inf'");
        assert_eq!(sql_literal(Engine::Postgres, number.kind, Some("1.5")), "1.5");
        assert_eq!(sql_literal(Engine::SqlServer, binary.kind, Some("0xDEAD")), "0xDEAD");
        assert_eq!(sql_literal(Engine::Postgres, binary.kind, Some("0xDEAD")), "'\\xDEAD'");
        assert_eq!(sql_literal(Engine::MySql, binary.kind, Some("0x")), "''");
        let preview = crate::result::binary_preview(&[0u8; 40]);
        assert!(sql_literal(Engine::SqlServer, binary.kind, Some(&preview)).starts_with("NULL /*"));
        let long = "x".repeat(crate::result::CELL_CUT_BYTES + 10);
        let cut = crate::result::cut_long(&long);
        let literal = sql_literal(Engine::Postgres, text.kind, Some(&cut));
        assert!(literal.ends_with("' /* cut at 4 KB */"));
        assert!(!literal.contains(CUT_MARK));
    }

    #[test]
    fn cells_become_filter_conditions() {
        let [id, name] = &columns()[..] else { unreachable!() };
        let condition = |column, value, matches| cell_condition(Engine::Postgres, column, value, matches);
        assert_eq!(condition(id, Some("7"), true).unwrap(), "\"id\" = 7");
        assert_eq!(
            condition(name, Some("O'B"), false).unwrap(),
            "(\"name\" <> 'O''B' OR \"name\" IS NULL)"
        );
        assert_eq!(condition(name, None, true).unwrap(), "\"name\" IS NULL");
        let long = "x".repeat(crate::result::CELL_CUT_BYTES + 1);
        assert!(condition(name, Some(&crate::result::cut_long(&long)), true).is_none());
    }

    #[test]
    fn json_keeps_repeated_names_and_big_decimals() {
        let id = ColumnMeta {
            name: "id".into(),
            type_name: "decimal".into(),
            kind: ColKind::Number,
        };
        let sel = Selection {
            columns: vec![&id, &id, &id],
            rows: vec![vec![Some("1"), Some("12345678901234567890.12"), Some("3581.50")]],
        };
        let json: serde_json::Value = serde_json::from_str(&to_json(&sel)).unwrap();
        assert_eq!(json[0]["id"], serde_json::json!(1));
        assert_eq!(json[0]["id_2"], serde_json::json!("12345678901234567890.12"));
        assert_eq!(json[0]["id_3"], serde_json::json!(3581.5));
    }

    #[test]
    fn finds_the_source_table() {
        let sql = "SELECT TOP (30) id FROM dbo.dealers WHERE id > 1 ORDER BY id;";
        assert_eq!(source_table(Engine::SqlServer, sql).as_deref(), Some("dbo.dealers"));
        assert_eq!(
            source_table(Engine::Postgres, "select * from demo.plans p").as_deref(),
            Some("demo.plans")
        );
        assert!(source_table(Engine::Postgres, "select * from a join b on a.id = b.id").is_none());
        assert!(source_table(Engine::Postgres, "select 1; select 2").is_none());
    }

    #[test]
    fn edits_only_go_back_to_the_table_that_was_read() {
        let shows = |sql: &str| shows_rows_of(Engine::Postgres, sql, "public", "users").is_ok();
        assert!(shows("SELECT * FROM \"public\".\"users\" LIMIT 100"));
        assert!(shows("SELECT id, u.name FROM Public.Users u WHERE id > 5 ORDER BY id"));
        assert!(!shows("SELECT * FROM public.\"Users\""));

        // Without a schema it can be a table of the same name in another one.
        let unnamed = |engine| shows_rows_of(engine, "SELECT * FROM users", "sales", "users");
        assert!(unnamed(Engine::Postgres).unwrap_err().contains("schema"));
        assert!(unnamed(Engine::SqlServer).unwrap_err().contains("schema"));
        assert_eq!(unnamed(Engine::MySql), Ok(()));
        let accented = |sql: &str| shows_rows_of(Engine::Postgres, sql, "public", "équipe");
        assert!(accented("SELECT * FROM public.Équipe").is_err());
        assert_eq!(accented("SELECT * FROM public.\"équipe\""), Ok(()));
        let hint = "SELECT * FROM dbo.users (NOLOCK)";
        assert_eq!(shows_rows_of(Engine::SqlServer, hint, "dbo", "users"), Ok(()));
        let old = "SELECT * FROM dbo.users FOR SYSTEM_TIME AS OF '2026-01-01'";
        assert!(shows_rows_of(Engine::SqlServer, old, "dbo", "users").is_err());
        let hidden = "SELECT * FROM /*M!other.*/users";
        assert!(shows_rows_of(Engine::MySql, hidden, "", "users").is_err());
        // `Users` is `users` for PostgreSQL, not this table.
        assert!(shows_rows_of(Engine::Postgres, "SELECT * FROM public.Users", "public", "Users").is_err());

        for sql in [
            "SELECT * FROM public.orders",
            "SELECT * FROM archive.users",
            "SELECT * FROM public.users AS u(name, id)",
            "SELECT * FROM public.users()",
            "SELECT * FROM other_db.public.users",
            "SELECT manager_id AS id, name FROM public.users",
            "SELECT DISTINCT id FROM public.users",
            "SELECT id FROM public.users GROUP BY id",
            "SELECT * FROM public.users JOIN orders ON true",
            "SELECT * FROM public.users UNION ALL SELECT * FROM public.users",
            "WITH users AS (SELECT * FROM orders) SELECT * FROM public.users",
            "SELECT * FROM public.users; SELECT * FROM orders",
        ] {
            assert!(!shows(sql), "{sql}");
        }
    }

    #[test]
    fn pretty_prints_json_only() {
        assert_eq!(pretty_json("{\"a\":1}").unwrap(), "{\n  \"a\": 1\n}");
        assert!(pretty_json("plain").is_none());
    }
}
