//! Copy formats for grid selections: TSV (pastes into Excel), CSV, JSON, INSERT.

use crate::config::Engine;
use crate::result::{CUT_MARK, ColKind, ColumnMeta, is_cut};

/// A rectangular selection: column metadata plus rows of cells.
pub struct Selection<'a> {
    pub columns: Vec<&'a ColumnMeta>,
    pub rows: Vec<Vec<Option<&'a str>>>,
}

fn quote_delimited(value: &str, delimiter: char) -> String {
    if value.contains(delimiter) || value.contains('"') || value.contains('\n') || value.contains('\r') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

/// Tab-separated values, no header, NULL as empty.
pub fn to_tsv(selection: &Selection) -> String {
    selection
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| quote_delimited(cell.unwrap_or(""), '\t'))
                .collect::<Vec<_>>()
                .join("\t")
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Comma-separated values with a header row.
pub fn to_csv(selection: &Selection) -> String {
    let header = selection
        .columns
        .iter()
        .map(|c| quote_delimited(&c.name, ','))
        .collect::<Vec<_>>()
        .join(",");
    let mut lines = vec![header];

    for row in &selection.rows {
        lines.push(
            row.iter()
                .map(|cell| quote_delimited(cell.unwrap_or(""), ','))
                .collect::<Vec<_>>()
                .join(","),
        );
    }

    lines.join("\r\n")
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
        ColKind::Binary => {
            let hex = value
                .strip_prefix("0x")
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));

            if hex.is_some() {
                return value.to_owned();
            }

            // The grid holds only a preview of long binary values.
            return format!("NULL /* binary value not copied: {value} */");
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
    use sqlparser::ast::{SetExpr, Statement, TableFactor};

    let statements = sqlparser::parser::Parser::parse_sql(&*crate::guard::dialect(engine), sql).ok()?;
    let [Statement::Query(query)] = statements.as_slice() else {
        return None;
    };
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    let [from] = select.from.as_slice() else {
        return None;
    };

    match &from.relation {
        TableFactor::Table { name, .. } if from.joins.is_empty() => Some(name.to_string()),
        _ => None,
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
        assert_eq!(to_tsv(&selection(&columns)), "1\t\"a\tb \"\"q\"\"\"\r\n2\t");
    }

    #[test]
    fn csv_has_header() {
        let columns = columns();
        assert_eq!(to_csv(&selection(&columns)), "id,name\r\n1,\"a\tb \"\"q\"\"\"\r\n2,");
    }

    #[test]
    fn json_keeps_types() {
        let columns = columns();
        let json: serde_json::Value = serde_json::from_str(&to_json(&selection(&columns))).unwrap();
        assert_eq!(json[0]["id"], serde_json::json!(1));
        assert_eq!(json[1]["name"], serde_json::Value::Null);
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
        let preview = crate::result::binary_preview(&[0u8; 40]);
        assert!(sql_literal(Engine::SqlServer, binary.kind, Some(&preview)).starts_with("NULL /*"));
        let long = "x".repeat(crate::result::CELL_CUT_BYTES + 10);
        let cut = crate::result::cut_long(&long);
        let literal = sql_literal(Engine::Postgres, text.kind, Some(&cut));
        assert!(literal.ends_with("' /* cut at 4 KB */"));
        assert!(!literal.contains(CUT_MARK));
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
    fn pretty_prints_json_only() {
        assert_eq!(pretty_json("{\"a\":1}").unwrap(), "{\n  \"a\": 1\n}");
        assert!(pretty_json("plain").is_none());
    }
}
