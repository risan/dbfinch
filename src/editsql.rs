//! SQL for cell edits in a table view. Values always go in as parameters;
//! names are quoted per engine.

use crate::config::Engine;
use crate::db::ParamStatement;

#[derive(Clone, Debug, PartialEq)]
pub struct EditTarget {
    pub engine: Engine,
    /// Empty for MySQL's current database.
    pub schema: String,
    pub table: String,
    pub key_columns: Vec<String>,
    /// (column, declared type) for every column; PostgreSQL casts to it.
    pub column_types: Vec<(String, String)>,
}

/// The rows a table tab shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableView {
    pub limit: usize,
    /// SQL conditions, all of which must hold.
    pub filters: Vec<String>,
    /// Column, and whether the order is descending.
    pub sort: Option<(String, bool)>,
}

impl TableView {
    /// The query for these rows of a table (its quoted name).
    pub fn select(&self, engine: Engine, table: &str) -> String {
        self.query(engine, table, Some(self.limit))
    }

    /// The same without the limit.
    pub fn select_all(&self, engine: Engine, table: &str) -> String {
        self.query(engine, table, None)
    }

    fn query(&self, engine: Engine, table: &str, limit: Option<usize>) -> String {
        let mut sql = match limit {
            Some(limit) if engine == Engine::SqlServer => format!("SELECT TOP ({limit}) * FROM {table}"),
            _ => format!("SELECT * FROM {table}"),
        };

        if !self.filters.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&self.filters.join(" AND "));
        }

        if let Some((column, descending)) = &self.sort {
            sql.push_str(" ORDER BY ");
            sql.push_str(&engine.quote_ident(column));

            if *descending {
                sql.push_str(" DESC");
            }
        }

        if let Some(limit) = limit
            && engine != Engine::SqlServer
        {
            sql.push_str(&format!(" LIMIT {limit}"));
        }

        sql
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RowEdit {
    Update {
        key: Vec<Option<String>>,
        changes: Vec<(String, Option<String>)>,
    },
    Insert {
        values: Vec<(String, Option<String>)>,
    },
    Delete {
        key: Vec<Option<String>>,
    },
}

impl EditTarget {
    pub fn qualified_table(&self) -> String {
        let table = self.engine.quote_ident(&self.table);

        if self.schema.is_empty() {
            table
        } else {
            format!("{}.{table}", self.engine.quote_ident(&self.schema))
        }
    }

    fn type_of(&self, column: &str) -> Option<&str> {
        self.column_types
            .iter()
            .find(|(name, _)| name == column)
            .map(|(_, ty)| ty.as_str())
    }
}

/// Builds parameters one by one, numbering placeholders per engine.
struct Builder<'a> {
    target: &'a EditTarget,
    params: Vec<Option<String>>,
}

impl<'a> Builder<'a> {
    fn new(target: &'a EditTarget) -> Self {
        Self {
            target,
            params: Vec::new(),
        }
    }

    /// Adds a value and returns its placeholder for `column`.
    fn bind(&mut self, column: &str, mut value: Option<String>) -> String {
        if self.target.engine == Engine::SqlServer
            && matches!(self.target.type_of(column), Some("datetime" | "smalldatetime"))
            && let Some(fixed) = value.as_deref().and_then(crate::db::fixed_date_order)
        {
            value = Some(fixed);
        }

        self.params.push(value);
        let n = self.params.len();

        match self.target.engine {
            Engine::SqlServer => format!("@P{n}"),
            Engine::MySql => "?".to_owned(),
            Engine::Postgres => match self.target.type_of(column) {
                Some(ty) => format!("CAST(${n}::text AS {ty})"),
                None => format!("${n}::text"),
            },
        }
    }

    fn key_condition(&mut self, key: &[Option<String>]) -> String {
        let target = self.target;
        target
            .key_columns
            .iter()
            .zip(key)
            .map(|(column, value)| {
                let name = target.engine.quote_ident(column);

                match value {
                    Some(value) => format!("{name} = {}", self.bind(column, Some(value.clone()))),
                    None => format!("{name} IS NULL"),
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    fn finish(self, sql: String) -> ParamStatement {
        ParamStatement {
            sql,
            params: self.params,
        }
    }
}

pub fn apply_statements(target: &EditTarget, edits: &[RowEdit]) -> Vec<ParamStatement> {
    edits.iter().map(|edit| statement_for(target, edit)).collect()
}

fn statement_for(target: &EditTarget, edit: &RowEdit) -> ParamStatement {
    let quote = |name: &str| target.engine.quote_ident(name);
    let table = target.qualified_table();
    let mut builder = Builder::new(target);

    match edit {
        RowEdit::Update { key, changes } => {
            let sets: Vec<String> = changes
                .iter()
                .map(|(column, value)| format!("{} = {}", quote(column), builder.bind(column, value.clone())))
                .collect();
            let condition = builder.key_condition(key);
            builder.finish(format!("UPDATE {table} SET {} WHERE {condition}", sets.join(", ")))
        }
        RowEdit::Insert { values } => {
            let columns: Vec<String> = values.iter().map(|(column, _)| quote(column)).collect();
            let placeholders: Vec<String> = values
                .iter()
                .map(|(column, value)| builder.bind(column, value.clone()))
                .collect();
            builder.finish(format!(
                "INSERT INTO {table} ({}) VALUES ({})",
                columns.join(", "),
                placeholders.join(", ")
            ))
        }
        RowEdit::Delete { key } => {
            let condition = builder.key_condition(key);
            builder.finish(format!("DELETE FROM {table} WHERE {condition}"))
        }
    }
}

/// Reads one column of one row by key, uncut (the value side panel).
pub fn fetch_value_statement(target: &EditTarget, column: &str, key: &[Option<String>]) -> ParamStatement {
    let name = target.engine.quote_ident(column);
    let selected = match target.engine {
        Engine::Postgres => format!("CAST({name} AS text)"),
        _ => name,
    };
    let mut builder = Builder::new(target);
    let condition = builder.key_condition(key);
    builder.finish(format!(
        "SELECT {selected} FROM {} WHERE {condition}",
        target.qualified_table()
    ))
}

/// Readable text for the preview dialog: each statement, then its values.
pub fn preview(statements: &[ParamStatement]) -> String {
    let mut text = String::new();

    for statement in statements {
        text.push_str(&statement.sql);
        text.push_str(";\n");

        if !statement.params.is_empty() {
            let values: Vec<String> = statement
                .params
                .iter()
                .enumerate()
                .map(|(i, value)| match value {
                    Some(value) => format!("  {} = '{}'", i + 1, value.replace('\'', "''")),
                    None => format!("  {} = NULL", i + 1),
                })
                .collect();
            text.push_str("-- values:\n--");
            text.push_str(&values.join("\n--"));
            text.push('\n');
        }

        text.push('\n');
    }

    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(engine: Engine, keys: &[&str]) -> EditTarget {
        EditTarget {
            engine,
            schema: if engine == Engine::MySql {
                String::new()
            } else {
                "dbo".into()
            },
            table: "order lines".into(),
            key_columns: keys.iter().map(|k| k.to_string()).collect(),
            column_types: vec![
                ("order_id".into(), "integer".into()),
                ("line".into(), "integer".into()),
                ("note".into(), "text".into()),
            ],
        }
    }

    #[test]
    fn table_views_filter_and_sort() {
        let mut view = TableView {
            limit: 5,
            ..Default::default()
        };
        assert_eq!(view.select(Engine::MySql, "`t`"), "SELECT * FROM `t` LIMIT 5");
        view.filters = vec!["[a] = 1".into(), "[b] IS NULL".into()];
        view.sort = Some(("a]b".into(), true));
        assert_eq!(
            view.select(Engine::SqlServer, "[dbo].[t]"),
            "SELECT TOP (5) * FROM [dbo].[t] WHERE [a] = 1 AND [b] IS NULL ORDER BY [a]]b] DESC"
        );
        view.filters.clear();
        assert_eq!(
            view.select(Engine::Postgres, "t"),
            "SELECT * FROM t ORDER BY \"a]b\" DESC LIMIT 5"
        );
    }

    #[test]
    fn updates_with_composite_keys_per_engine() {
        let edit = RowEdit::Update {
            key: vec![Some("7".into()), Some("2".into())],
            changes: vec![("note".into(), Some("it's".into()))],
        };

        let sql = |engine| statement_for(&target(engine, &["order_id", "line"]), &edit);

        let mssql = sql(Engine::SqlServer);
        assert_eq!(
            mssql.sql,
            "UPDATE [dbo].[order lines] SET [note] = @P1 WHERE [order_id] = @P2 AND [line] = @P3"
        );
        assert_eq!(
            mssql.params,
            vec![Some("it's".into()), Some("7".into()), Some("2".into())]
        );

        let pg = sql(Engine::Postgres);
        assert_eq!(
            pg.sql,
            "UPDATE \"dbo\".\"order lines\" SET \"note\" = CAST($1::text AS text) \
             WHERE \"order_id\" = CAST($2::text AS integer) AND \"line\" = CAST($3::text AS integer)"
        );

        let mysql = sql(Engine::MySql);
        assert_eq!(
            mysql.sql,
            "UPDATE `order lines` SET `note` = ? WHERE `order_id` = ? AND `line` = ?"
        );
        assert_eq!(mysql.params.len(), 3);
    }

    #[test]
    fn values_are_never_pasted_into_sql() {
        let edit = RowEdit::Insert {
            values: vec![
                ("order_id".into(), Some("1; DROP TABLE x".into())),
                ("note".into(), None),
            ],
        };
        let statement = statement_for(&target(Engine::SqlServer, &["order_id"]), &edit);
        assert!(!statement.sql.contains("DROP"));
        assert_eq!(
            statement.sql,
            "INSERT INTO [dbo].[order lines] ([order_id], [note]) VALUES (@P1, @P2)"
        );
        assert_eq!(statement.params[1], None);
    }

    #[test]
    fn a_date_is_sent_in_the_same_order_for_every_login() {
        let edit = RowEdit::Update {
            key: vec![Some("2026-01-02 03:04:05".into())],
            changes: vec![("note".into(), Some("2026-01-02".into()))],
        };
        let params = |engine, ty: &str| {
            let mut target = target(engine, &["order_id"]);
            target.column_types[0].1 = ty.into();
            statement_for(&target, &edit).params
        };
        let text = |value: &str| Some(value.to_owned());

        for ty in ["datetime", "smalldatetime"] {
            assert_eq!(
                params(Engine::SqlServer, ty),
                [text("2026-01-02"), text("2026-01-02T03:04:05")],
                "only the column of that type"
            );
        }

        for (engine, ty) in [(Engine::SqlServer, "nvarchar(40)"), (Engine::MySql, "datetime")] {
            assert_eq!(params(engine, ty), [text("2026-01-02"), text("2026-01-02 03:04:05")]);
        }
    }

    #[test]
    fn deletes_by_key() {
        let edit = RowEdit::Delete {
            key: vec![Some("5".into())],
        };
        let statement = statement_for(&target(Engine::MySql, &["order_id"]), &edit);
        assert_eq!(statement.sql, "DELETE FROM `order lines` WHERE `order_id` = ?");
    }

    #[test]
    fn quotes_hostile_names() {
        let mut t = target(Engine::SqlServer, &["a]b"]);
        t.table = "x]y".into();
        let statement = statement_for(
            &t,
            &RowEdit::Delete {
                key: vec![Some("1".into())],
            },
        );
        assert_eq!(statement.sql, "DELETE FROM [dbo].[x]]y] WHERE [a]]b] = @P1");
    }

    #[test]
    fn fetches_full_values() {
        let statement = fetch_value_statement(&target(Engine::Postgres, &["order_id"]), "note", &[Some("3".into())]);
        assert_eq!(
            statement.sql,
            "SELECT CAST(\"note\" AS text) FROM \"dbo\".\"order lines\" WHERE \"order_id\" = CAST($1::text AS integer)"
        );
    }

    #[test]
    fn previews_with_values() {
        let statement = statement_for(
            &target(Engine::SqlServer, &["order_id"]),
            &RowEdit::Delete {
                key: vec![Some("5".into())],
            },
        );
        let text = preview(&[statement]);
        assert!(text.contains("DELETE FROM"));
        assert!(text.contains("1 = '5'"));
    }
}
