//! Writes the CREATE script of a table from the rows of the system tables.
//!
//! A wrong script is worse than none. So the servers are asked for whole rows,
//! each value that is written is taken out of its row, and what stays behind
//! and is not the usual value is named in a comment at the top. That also
//! covers settings of a newer server that DBFinch does not know.

use std::collections::BTreeMap;

use super::{DbError, DbResult, MAY_NOT_READ, comment_line, left_out};
use crate::config::Engine;

/// One row of a system table, without its NULL values. Values that a query adds
/// have names that start with `x_`.
#[derive(Clone, Debug, Default)]
pub(super) struct CatalogRow(BTreeMap<String, String>);

impl CatalogRow {
    pub fn new(values: impl IntoIterator<Item = (String, Option<String>)>) -> Self {
        Self(
            values
                .into_iter()
                .filter_map(|(name, value)| Some((name, value?)))
                .collect(),
        )
    }

    /// Reads a row that PostgreSQL wrote as JSON.
    pub fn from_json(json: &str) -> DbResult<Self> {
        let unexpected = || DbError::new("The server gave an unexpected answer.");
        let object: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(json).map_err(|_| unexpected())?;
        Ok(Self::new(object.into_iter().map(|(name, value)| {
            let value = match value {
                serde_json::Value::Null => None,
                serde_json::Value::String(text) => Some(text),
                other => Some(other.to_string()),
            };
            (name, value)
        })))
    }

    fn take(&mut self, name: &str) -> Option<String> {
        self.0.remove(name)
    }

    /// Empty when it is NULL.
    fn text(&mut self, name: &str) -> String {
        self.take(name).unwrap_or_default()
    }

    fn is(&mut self, name: &str) -> bool {
        matches!(self.take(name).as_deref(), Some("1" | "true"))
    }

    fn peek(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }

    /// What must be there, unless the user may not see it.
    fn need(&mut self, name: &str) -> DbResult<String> {
        self.take(name).ok_or_else(|| DbError::new(MAY_NOT_READ))
    }

    /// Names the values that nobody took and that mean something.
    fn rest(self, of: &str, ignored: &[&str], usual: &[(&str, &str)], missing: &mut Vec<String>) {
        for (name, value) in self.0 {
            let empty = matches!(value.as_str(), "" | "0" | "false" | "[]" | "{}");
            let described = name.ends_with("_desc");

            if !empty && !described && !ignored.contains(&name.as_str()) && !usual.contains(&(&name, &value)) {
                missing.push(format!("{name} = {value} of {of}"));
            }
        }
    }
}

fn refuse(what: &str) -> DbError {
    DbError::new(format!("DBFinch cannot write the CREATE script of {what}."))
}

/// The lines between the brackets of `CREATE TABLE`.
fn in_brackets(lines: &[String]) -> String {
    match lines {
        [] => "()".to_owned(),
        lines => format!("(\n    {}\n)", lines.join(",\n    ")),
    }
}

// ----- SQL Server -----

#[derive(Default)]
pub(super) struct SqlServerTable {
    pub schema: String,
    pub name: String,
    /// `sys.tables`
    pub table: CatalogRow,
    /// `sys.columns` with the type, the identity and the computed text.
    pub columns: Vec<CatalogRow>,
    /// `sys.default_constraints`
    pub defaults: Vec<CatalogRow>,
    /// `sys.check_constraints`
    pub checks: Vec<CatalogRow>,
    /// `sys.indexes` with the key constraint, and the heap.
    pub indexes: Vec<CatalogRow>,
    /// `sys.index_columns` in their order.
    pub index_columns: Vec<CatalogRow>,
    /// `sys.partitions`
    pub partitions: Vec<CatalogRow>,
    /// `sys.stats` that belong to indexes.
    pub statistics: Vec<CatalogRow>,
    /// `sys.foreign_keys` with the other table.
    pub foreign_keys: Vec<CatalogRow>,
    /// `sys.foreign_key_columns` in their order.
    pub foreign_key_columns: Vec<CatalogRow>,
    /// Things that hang on the table and are not written.
    pub missing: Vec<String>,
}

/// What every constraint and table has in `sys.objects`.
const OBJECT: &[&str] = &[
    "name",
    "object_id",
    "schema_id",
    "parent_object_id",
    "type",
    "create_date",
    "modify_date",
];

pub(super) fn sql_server(source: SqlServerTable) -> DbResult<String> {
    let SqlServerTable {
        schema,
        name,
        mut table,
        columns,
        mut defaults,
        checks,
        indexes,
        index_columns,
        partitions,
        statistics,
        foreign_keys,
        foreign_key_columns,
        mut missing,
    } = source;
    let quote = |name: &str| Engine::SqlServer.quote_ident(name);
    let full_name = format!("{}.{}", quote(&schema), quote(&name));

    for (setting, what) in [
        ("is_memory_optimized", "a memory-optimized table"),
        ("temporal_type", "a temporal table"),
        ("is_external", "an external table"),
        ("is_node", "a graph table"),
        ("is_edge", "a graph table"),
        ("is_filetable", "a FileTable"),
        ("ledger_type", "a ledger table"),
    ] {
        if !matches!(table.peek(setting), "" | "0" | "false") {
            return Err(refuse(what));
        }
    }

    let mut notes = String::new();

    if table
        .take("uses_ansi_nulls")
        .is_some_and(|on| on == "0" || on == "false")
    {
        notes.push_str(&comment_line(
            "Made with SET ANSI_NULLS OFF. Set it again before you run this.",
        ));
    }

    let mut after = Vec::new();

    match table.text("lock_escalation").as_str() {
        "1" => after.push(format!("ALTER TABLE {full_name} SET (LOCK_ESCALATION = DISABLE);")),
        "2" => after.push(format!("ALTER TABLE {full_name} SET (LOCK_ESCALATION = AUTO);")),
        _ => {}
    }

    let space = table.take("x_lob_space");
    table.take("lob_data_space_id");
    missing.extend(space.map(|space| format!("file group {space} of the large values")));
    let ignored = [OBJECT, &["max_column_id_used"]].concat();
    let usual = [("data_retention_period", "-1"), ("data_retention_period_unit", "-1")];
    table.rest("the table", &ignored, &usual, &mut missing);

    let mut lines = Vec::new();

    for column in columns {
        lines.push(sql_server_column(column, &mut defaults, &mut missing)?);
    }

    // A row without its column would be lost.
    if !defaults.is_empty() {
        return Err(DbError::new(MAY_NOT_READ));
    }

    let mut options = String::new();
    let mut after_indexes = Vec::new();
    let mut disabled_indexes = Vec::new();

    for index in indexes {
        let id = index.peek("index_id").to_owned();
        let columns = index_columns.iter().filter(|c| c.peek("index_id") == id).cloned();
        let storage = partitions.iter().find(|p| p.peek("index_id") == id).cloned();
        let index = SqlServerIndex::read(index, storage.unwrap_or_default(), columns.collect(), &mut missing)?;

        let disabled = match index {
            SqlServerIndex::Heap(with) => {
                options = with;
                None
            }
            SqlServerIndex::Constraint { line, disabled } => {
                lines.push(line);
                disabled
            }
            SqlServerIndex::Own {
                before,
                after,
                disabled,
            } => {
                after_indexes.push(format!("CREATE {before} ON {full_name}{after};"));
                disabled
            }
            SqlServerIndex::NotWritten => None,
        };

        if let Some(name) = disabled {
            let statement = format!("ALTER INDEX {name} ON {full_name} DISABLE;");
            // The clustered index goes last, and takes the others with it.
            let place = if id == "1" { disabled_indexes.len() } else { 0 };
            disabled_indexes.insert(place, statement);
        }
    }

    after.extend(after_indexes);

    for mut check in checks {
        let text = format!(
            "CHECK {}{}",
            if check.is("is_not_for_replication") {
                "NOT FOR REPLICATION "
            } else {
                ""
            },
            check.need("definition")?
        );
        let state = ConstraintState::read(&mut check);

        if state.trusted && !state.disabled {
            lines.push(format!("{}{text}", state.prefix));
        } else {
            after.extend(state.statements(&full_name, &text, &mut missing));
        }

        let ignored = [OBJECT, &["parent_column_id", "uses_database_collation"]].concat();
        check.rest(&format!("check {}", state.name), &ignored, &[], &mut missing);
    }

    for mut key in foreign_keys {
        let id = key.peek("object_id").to_owned();
        let (mut from, mut to) = (Vec::new(), Vec::new());

        for column in foreign_key_columns
            .iter()
            .filter(|c| c.peek("constraint_object_id") == id)
        {
            let mut column = column.clone();
            from.push(quote(&column.need("x_column")?));
            to.push(quote(&column.need("x_ref_column")?));
        }

        if from.is_empty() {
            return Err(DbError::new(MAY_NOT_READ));
        }

        let mut text = format!(
            "FOREIGN KEY ({}) REFERENCES {}.{} ({})",
            from.join(", "),
            quote(&key.need("x_ref_schema")?),
            quote(&key.need("x_ref_table")?),
            to.join(", ")
        );

        for (column, when) in [
            ("delete_referential_action", "DELETE"),
            ("update_referential_action", "UPDATE"),
        ] {
            let rule = match key.text(column).as_str() {
                "1" => "CASCADE",
                "2" => "SET NULL",
                "3" => "SET DEFAULT",
                _ => continue,
            };
            text.push_str(&format!(" ON {when} {rule}"));
        }

        if key.is("is_not_for_replication") {
            text.push_str(" NOT FOR REPLICATION");
        }

        let state = ConstraintState::read(&mut key);
        after.extend(state.statements(&full_name, &text, &mut missing));
        let ignored = [OBJECT, &["referenced_object_id", "key_index_id"]].concat();
        key.rest(&format!("foreign key {}", state.name), &ignored, &[], &mut missing);
    }

    for mut statistics in statistics {
        let of = format!("statistics {}", statistics.text("name"));
        // The index has the filter and `no_recompute`.
        let ignored = [
            "object_id",
            "stats_id",
            "no_recompute",
            "has_filter",
            "filter_definition",
        ];
        statistics.rest(&of, &ignored, &[], &mut missing);
    }

    // Nothing can be added to a table without its clustered index, and no key
    // can refer to a disabled one.
    after.extend(disabled_indexes);
    notes.push_str(&left_out(&missing));
    let mut script = format!("{notes}CREATE TABLE {full_name} {}{options};\n", in_brackets(&lines));

    for statement in after {
        script.push_str(&format!("\n{statement}\n"));
    }

    Ok(script)
}

fn sql_server_column(
    mut column: CatalogRow,
    defaults: &mut Vec<CatalogRow>,
    missing: &mut Vec<String>,
) -> DbResult<String> {
    let quote = |name: &str| Engine::SqlServer.quote_ident(name);
    let name = column.need("name")?;
    let of = format!("column {name}");
    let id = column.text("column_id");
    let nullable = column.is("is_nullable");
    let kind = column.need("x_type")?;
    let mut line = quote(&name);

    if !matches!(column.peek("encryption_type"), "" | "0") {
        return Err(refuse("a table with Always Encrypted columns"));
    }

    if column.is("is_filestream") {
        return Err(refuse("a table with FILESTREAM columns"));
    }

    if !matches!(column.peek("generated_always_type"), "" | "0") {
        return Err(refuse("a table with a SYSTEM_TIME period"));
    }

    // Text and binary columns from an old `SET ANSI_PADDING OFF`.
    let padded = column.is("is_ansi_padded");
    let base = column.text("x_base_type");

    if !padded && matches!(base.as_str(), "char" | "varchar" | "binary" | "varbinary") {
        missing.push(format!("ANSI_PADDING OFF of {of}"));
    }

    let default_id = column.text("default_object_id");
    let default = defaults.iter().position(|d| d.peek("parent_column_id") == id);

    match default.map(|index| defaults.remove(index)) {
        Some(mut default) => {
            let text = default.need("definition")?;
            let prefix = constraint_prefix(&mut default);
            // Written at the end of the column.
            column.0.insert("x_default".into(), format!("{prefix}DEFAULT {text}"));
            let ignored = [OBJECT, &["parent_column_id"]].concat();
            default.rest(&format!("the default of {of}"), &ignored, &[], missing);
        }
        None if !matches!(default_id.as_str(), "" | "0") => missing.push(format!("the bound default of {of}")),
        None => {}
    }

    if column.is("is_computed") {
        line.push_str(&format!(" AS {}", column.need("x_computed")?));

        if column.is("x_persisted") {
            line.push_str(" PERSISTED");

            if !nullable {
                line.push_str(" NOT NULL");
            }
        }

        // They follow from the text.
        for name in ["collation_name", "x_database_collation"] {
            column.take(name);
        }
    } else {
        line.push(' ');

        if column.is("x_user_type") {
            line.push_str(&format!("{}.{}", quote(&column.need("x_type_schema")?), quote(&kind)));
            let collation = column.text("collation_name");

            // `COLLATE` is not allowed here.
            if !collation.is_empty() && collation != column.peek("x_database_collation") {
                missing.push(format!("collation {collation} of {of}"));
            }
        } else {
            let number = |text: &str| text.parse::<i32>().unwrap_or_default();
            line.push_str(&match column.take("vector_dimensions") {
                Some(dimensions) => format!("{kind}({dimensions})"),
                None => super::mssql::full_type_name(
                    &kind,
                    number(column.peek("max_length")) as i16,
                    number(column.peek("precision")) as u8,
                    number(column.peek("scale")) as u8,
                ),
            });
            let collation = column.text("collation_name");

            if !collation.is_empty() && collation != column.peek("x_database_collation") {
                line.push_str(&format!(" COLLATE {collation}"));
            }
        }

        column.take("x_database_collation");

        if column.is("is_column_set") {
            line.push_str(" COLUMN_SET FOR ALL_SPARSE_COLUMNS");
        } else {
            if column.is("is_sparse") {
                line.push_str(" SPARSE");
            }

            if column.is("is_identity") {
                line.push_str(&format!(
                    " IDENTITY({},{})",
                    column.need("x_seed")?,
                    column.need("x_increment")?
                ));

                if column.is("x_not_for_replication") {
                    line.push_str(" NOT FOR REPLICATION");
                }
            }

            line.push_str(if nullable { " NULL" } else { " NOT NULL" });

            if column.is("is_rowguidcol") {
                line.push_str(" ROWGUIDCOL");
            }
        }
    }

    if let Some(default) = column.take("x_default") {
        line.push_str(&format!(" {default}"));
    }

    let ignored = [
        "object_id",
        "system_type_id",
        "user_type_id",
        "max_length",
        "precision",
        "scale",
        "x_type_schema",
    ];
    column.rest(&of, &ignored, &[], missing);
    Ok(line)
}

/// `CONSTRAINT [name] `, or nothing when the server made the name up.
fn constraint_prefix(row: &mut CatalogRow) -> String {
    if row.is("is_system_named") {
        String::new()
    } else {
        format!("CONSTRAINT {} ", Engine::SqlServer.quote_ident(row.peek("name")))
    }
}

/// Whether a check or foreign key is on, and whether the server has checked the
/// rows that were there.
struct ConstraintState {
    name: String,
    prefix: String,
    trusted: bool,
    disabled: bool,
}

impl ConstraintState {
    fn read(row: &mut CatalogRow) -> Self {
        Self {
            name: row.peek("name").to_owned(),
            prefix: constraint_prefix(row),
            trusted: !row.is("is_not_trusted"),
            disabled: row.is("is_disabled"),
        }
    }

    fn statements(&self, table: &str, text: &str, missing: &mut Vec<String>) -> Vec<String> {
        let how = if self.trusted { "" } else { "WITH NOCHECK " };
        let mut statements = vec![format!("ALTER TABLE {table} {how}ADD {}{text};", self.prefix)];

        if self.disabled && self.prefix.is_empty() {
            // It gets another name, which nobody knows yet.
            missing.push(format!("the disabled state of {}", self.name));
        } else if self.disabled {
            let name = Engine::SqlServer.quote_ident(&self.name);
            statements.push(format!("ALTER TABLE {table} NOCHECK CONSTRAINT {name};"));
        }

        statements
    }
}

enum SqlServerIndex {
    /// The options of the table itself.
    Heap(String),
    Constraint {
        line: String,
        disabled: Option<String>,
    },
    Own {
        before: String,
        after: String,
        disabled: Option<String>,
    },
    NotWritten,
}

impl SqlServerIndex {
    fn read(
        mut index: CatalogRow,
        mut storage: CatalogRow,
        columns: Vec<CatalogRow>,
        missing: &mut Vec<String>,
    ) -> DbResult<Self> {
        let quote = |name: &str| Engine::SqlServer.quote_ident(name);
        let name = index.text("name");
        let of = if name.is_empty() {
            "the table".to_owned()
        } else {
            format!("index {name}")
        };
        let kind = index.text("type");

        if index.text("x_space_type").trim() == "PS" {
            return Err(refuse("a partitioned table"));
        }

        if !matches!(kind.as_str(), "0" | "1" | "2" | "5" | "6") {
            missing.push(of);
            return Ok(Self::NotWritten);
        }

        if let Some(space) = index.take("x_space") {
            missing.push(format!("file group {space} of {of}"));
        }

        let columnstore = matches!(kind.as_str(), "5" | "6");
        let with = index_options(&mut index, &mut storage, columnstore, missing, &of);
        let ignored = [
            "partition_id",
            "object_id",
            "index_id",
            "partition_number",
            "hobt_id",
            "rows",
        ];
        storage.rest(&of, &ignored, &[], missing);
        let key = index.take("x_key");
        let unique = index.is("is_unique");
        let disabled = index.is("is_disabled").then(|| quote(&name));
        let filter = index.take("filter_definition");

        // The filter itself could be hidden.
        if index.is("has_filter") && filter.is_none() {
            return Err(DbError::new(MAY_NOT_READ));
        }

        let filter = filter.map(|filter| format!(" WHERE {filter}")).unwrap_or_default();
        let (mut keys, mut included) = (Vec::new(), Vec::new());

        for mut column in columns {
            let name = quote(&column.need("x_name")?);
            let descending = column.is("is_descending_key");
            let extra = column.is("is_included_column");

            if extra && !columnstore {
                included.push(name);
            } else {
                keys.push(if descending { format!("{name} DESC") } else { name });
            }

            let ignored = ["object_id", "index_id", "index_column_id", "column_id", "key_ordinal"];
            column.rest(&of, &ignored, &[], missing);
        }

        let keys = keys.join(", ");
        let named = !index.is("x_key_system_named");
        let ignored = [
            "object_id",
            "index_id",
            "data_space_id",
            "is_primary_key",
            "is_unique_constraint",
        ];
        index.rest(&of, &ignored, &[], missing);
        let clustered = if matches!(kind.as_str(), "1" | "5") {
            "CLUSTERED"
        } else {
            "NONCLUSTERED"
        };

        Ok(match (kind.as_str(), key.as_deref().map(str::trim)) {
            ("0", _) => Self::Heap(with),
            (_, Some(key)) => {
                let words = if key == "PK" { "PRIMARY KEY" } else { "UNIQUE" };
                let prefix = if named {
                    format!("CONSTRAINT {} ", quote(&name))
                } else {
                    String::new()
                };

                if disabled.is_some() && !named {
                    missing.push(format!("the disabled state of {name}"));
                }

                Self::Constraint {
                    line: format!("{prefix}{words} {clustered} ({keys}){with}"),
                    disabled: disabled.filter(|_| named),
                }
            }
            ("5" | "6", None) => Self::Own {
                before: format!("{clustered} COLUMNSTORE INDEX {}", quote(&name)),
                after: if kind == "5" {
                    with
                } else {
                    format!(" ({keys}){filter}{with}")
                },
                disabled,
            },
            (_, None) => {
                let unique = if unique { "UNIQUE " } else { "" };
                let included = match included.as_slice() {
                    [] => String::new(),
                    names => format!(" INCLUDE ({})", names.join(", ")),
                };
                Self::Own {
                    before: format!("{unique}{clustered} INDEX {}", quote(&name)),
                    after: format!(" ({keys}){included}{filter}{with}"),
                    disabled,
                }
            }
        })
    }
}

fn index_options(
    index: &mut CatalogRow,
    storage: &mut CatalogRow,
    columnstore: bool,
    missing: &mut Vec<String>,
    of: &str,
) -> String {
    let mut options = Vec::new();
    let fill = index.text("fill_factor");

    if !matches!(fill.as_str(), "" | "0") {
        options.push(format!("FILLFACTOR = {fill}"));
    }

    for (name, option) in [
        ("is_padded", "PAD_INDEX"),
        ("ignore_dup_key", "IGNORE_DUP_KEY"),
        ("x_no_recompute", "STATISTICS_NORECOMPUTE"),
        ("optimize_for_sequential_key", "OPTIMIZE_FOR_SEQUENTIAL_KEY"),
    ] {
        if index.is(name) {
            options.push(format!("{option} = ON"));
        }
    }

    for (name, option) in [
        ("allow_row_locks", "ALLOW_ROW_LOCKS"),
        ("allow_page_locks", "ALLOW_PAGE_LOCKS"),
    ] {
        let off = matches!(index.take(name).as_deref(), Some("0" | "false"));

        if off && !columnstore && index.peek("type") != "0" && index.peek("index_id") != "0" {
            options.push(format!("{option} = OFF"));
        }
    }

    let delay = index.text("compression_delay");

    if !matches!(delay.as_str(), "" | "0") {
        options.push(format!("COMPRESSION_DELAY = {delay}"));
    }

    if storage.is("xml_compression") {
        options.push("XML_COMPRESSION = ON".into());
    }

    match (storage.text("data_compression").as_str(), columnstore) {
        ("" | "0", _) | ("3", true) => {}
        ("1", _) => options.push("DATA_COMPRESSION = ROW".into()),
        ("2", _) => options.push("DATA_COMPRESSION = PAGE".into()),
        ("4", true) => options.push("DATA_COMPRESSION = COLUMNSTORE_ARCHIVE".into()),
        (other, _) => missing.push(format!("data compression {other} of {of}")),
    }

    match options.as_slice() {
        [] => String::new(),
        options => format!(" WITH ({})", options.join(", ")),
    }
}

// ----- PostgreSQL -----

#[derive(Default)]
pub(super) struct PostgresTable {
    pub version: u32,
    pub schema: String,
    pub name: String,
    /// `pg_class`
    pub table: CatalogRow,
    /// The tables it inherits from or is a partition of, with their quotes.
    pub parents: Vec<String>,
    /// The names of their columns, in the order that `INHERITS` gives them.
    pub parent_columns: Vec<String>,
    /// `pg_attribute` with the type and the default.
    pub columns: Vec<CatalogRow>,
    /// The sequences behind `serial` and identity columns.
    pub sequences: Vec<CatalogRow>,
    pub constraints: Vec<CatalogRow>,
    /// Those without a constraint.
    pub indexes: Vec<CatalogRow>,
    /// Things that hang on the table and are not written.
    pub missing: Vec<String>,
}

pub(super) fn postgres(source: PostgresTable) -> DbResult<String> {
    let PostgresTable {
        version,
        schema,
        name,
        mut table,
        parents,
        parent_columns,
        columns,
        sequences,
        constraints,
        indexes,
        mut missing,
    } = source;
    let quote = |name: &str| Engine::Postgres.quote_ident(name);
    let full_name = format!("{}.{}", quote(&schema), quote(&name));

    if table.take("relkind").as_deref() == Some("f") {
        return Err(refuse("a foreign table"));
    }

    if !matches!(table.text("reloftype").as_str(), "" | "0") {
        return Err(refuse("a table that was made from a type"));
    }

    let unlogged = match table.text("relpersistence").as_str() {
        "p" => "",
        "u" => "UNLOGGED ",
        _ => return Err(refuse("a temporary table")),
    };
    let partition = table.is("relispartition");
    // A child of a partitioned table is written whole and attached at the end:
    // so the order of its columns and the names of its indexes stay.
    // So is a child that got its parent later, when its columns are in an order
    // that `INHERITS` does not give.
    let names: Vec<&str> = columns.iter().map(|c| c.peek("attname")).collect();
    let from_parent = |name: &str| parent_columns.iter().any(|parent| parent == name);
    let own = names.iter().copied().filter(|name| !from_parent(name));
    let same_order = parent_columns
        .iter()
        .map(String::as_str)
        .chain(own)
        .eq(names.iter().copied());
    let is_child = !partition && !parents.is_empty();
    let all_local = columns.iter().all(|c| c.peek("attislocal") == "true");
    // Before version 16 `INHERITS` does not take an expression that the parent
    // has too.
    let generated_twice = |c: &CatalogRow| {
        version < 16 && !c.peek("attgenerated").is_empty() && !matches!(c.peek("attinhcount"), "" | "0")
    };
    let adopted = is_child && all_local && (!same_order || columns.iter().any(generated_twice));
    let inherits = is_child && !adopted;

    if inherits && !same_order {
        missing.push("the order of the columns".into());
    }

    if table.is("relrowsecurity") {
        missing.push("row security".into());
    }

    if table.is("relforcerowsecurity") {
        missing.push("forced row security".into());
    }

    if table.take("relreplident").is_some_and(|identity| identity != "d") {
        missing.push("the replica identity".into());
    }

    if let Some(method) = table.take("x_access").filter(|method| method != "heap") {
        missing.push(format!("access method {method}"));
    }

    if let Some(space) = table.take("x_space") {
        missing.push(format!("tablespace {space}"));
    }

    if let Some(owner) = table.take("x_owner") {
        missing.push(format!("owner {owner}"));
    }

    let has_permissions = |rows: &[CatalogRow], name: &str| rows.iter().any(|row| !row.peek(name).is_empty());

    if table.take("relacl").is_some() || has_permissions(&columns, "attacl") || has_permissions(&sequences, "x_acl") {
        missing.push("permissions".into());
    }

    let options: Vec<String> = [table.take("x_options"), table.take("x_toast_options")]
        .into_iter()
        .flatten()
        .collect();
    let options = match options.as_slice() {
        [] => String::new(),
        options => format!(" WITH ({})", options.join(", ")),
    };
    let key = table.take("x_partition_key").map(|key| format!(" PARTITION BY {key}"));
    let bound = table.take("x_bound");
    let comment = table.take("x_comment");
    let ignored = [
        "oid",
        "relname",
        "relnamespace",
        "reltype",
        "relowner",
        "relam",
        "relfilenode",
        "reltablespace",
        "relpages",
        "reltuples",
        "relallvisible",
        "relallfrozen",
        "reltoastrelid",
        "relhasindex",
        "relnatts",
        "relchecks",
        // The rules and triggers are listed by name.
        "relhasrules",
        "relhastriggers",
        "relhassubclass",
        "relispopulated",
        "relrewrite",
        "relfrozenxid",
        "relminmxid",
        "reloptions",
        "relpartbound",
    ];
    table.rest("the table", &ignored, &[], &mut missing);

    let mut before = Vec::new();
    let mut lines = Vec::new();
    let mut after = Vec::new();
    let mut comments: Vec<String> = comment
        .map(|text| format!("COMMENT ON TABLE {full_name} IS {text};"))
        .into_iter()
        .collect();
    let mut last = Vec::new();

    for mut column in columns {
        let column_name = column.need("attname")?;
        let quoted = quote(&column_name);
        let is = |s: &&CatalogRow, kind: &str| s.peek("x_column") == column_name && s.peek("x_kind") == kind;

        for sequence in sequences.iter().filter(|s| s.peek("x_column") == column_name) {
            if let Some(text) = sequence.clone().take("x_comment") {
                let sequence = Sequence::read(sequence.clone())?;
                comments.push(format!("COMMENT ON SEQUENCE {} IS {text};", sequence.full_name));
            }
        }

        for sequence in sequences.iter().filter(|s| is(s, "a")) {
            let sequence = Sequence::read(sequence.clone())?;
            before.push(format!(
                "CREATE {}SEQUENCE {} AS {}{};",
                sequence.unlogged, sequence.full_name, sequence.kind, sequence.options
            ));
            after.push(format!(
                "ALTER SEQUENCE {} OWNED BY {full_name}.{quoted};",
                sequence.full_name
            ));
        }

        if let Some(text) = column.take("x_comment") {
            comments.push(format!("COMMENT ON COLUMN {full_name}.{quoted} IS {text};"));
        }

        if let Some(text) = column.take("x_not_null_comment") {
            // An inherited one gets the name that the parent has.
            let parent = column.peek("x_parent_not_null_name");
            let own = if inherits && column.peek("attislocal") != "true" && !parent.is_empty() {
                parent
            } else {
                column.peek("x_not_null_name")
            };
            comments.push(format!(
                "COMMENT ON CONSTRAINT {} ON {full_name} IS {text};",
                quote(own)
            ));
        }

        let mut local = column.is("attislocal");
        let differing_defaults = column
            .text("x_parent_defaults")
            .parse::<u32>()
            .is_ok_and(|count| count > 1);

        // The server wants to be told which default to take.
        if inherits && !local && differing_defaults {
            missing.push(format!("that column {column_name} comes only from its parents"));
            local = true;
        }

        if inherits && !local {
            after.extend(changes_of_inherited(
                &mut column,
                &full_name,
                &format!("{name}_{column_name}_not_null"),
                &quoted,
                &mut missing,
            ));
        } else {
            // One that a parent has too stands where the parent has it.
            let also_inherited = inherits && !matches!(column.peek("attinhcount"), "" | "0");

            if (adopted || also_inherited)
                && column.peek("x_parent_not_null") == "true"
                && column.peek("attnotnull") != "true"
            {
                // The parent asks for it only at the start.
                last.push(format!(
                    "ALTER TABLE ONLY {full_name} ALTER COLUMN {quoted} DROP NOT NULL;"
                ));
                column.0.insert("attnotnull".into(), "true".into());
            }

            if also_inherited && generated_twice(&column) {
                if column.take("x_default") != column.take("x_parent_default") {
                    missing.push(format!("the expression of column {column_name}"));
                }

                column.take("attgenerated");
            } else if also_inherited {
                // It would come from the parent again.
                if column.peek("x_default").is_empty() && !column.peek("x_parent_default").is_empty() {
                    after.push(format!(
                        "ALTER TABLE ONLY {full_name} ALTER COLUMN {quoted} DROP DEFAULT;"
                    ));

                    if differing_defaults {
                        column.0.insert("x_default".into(), "NULL".into());
                    }
                }
            }

            if also_inherited && column.peek("x_not_null_local") == "false" {
                column.take("attnotnull");
            }

            let identity = sequences.iter().find(|s| is(s, "i")).cloned();
            lines.push(postgres_column(
                &mut column,
                &schema,
                &name,
                &column_name,
                identity,
                &mut missing,
            )?);
        }

        rest_of_column(column, &column_name, &mut missing);
    }

    let mut foreign_keys = Vec::new();

    for mut constraint in constraints {
        let local = constraint.is("x_local");
        let constraint_name = constraint.need("x_name")?;
        let quoted = quote(&constraint_name);

        // The parent makes these.
        if constraint.is("x_from_parent") || inherits && !local {
            if let Some(comment) = constraint.take("x_comment") {
                comments.push(format!("COMMENT ON CONSTRAINT {quoted} ON {full_name} IS {comment};"));
            }

            if constraint.is("x_other_validity") {
                missing.push(format!("the validated state of constraint {constraint_name}"));
            }

            continue;
        }

        let kind = constraint.text("x_kind");
        let mut text = constraint.need("x_text")?;

        if adopted && !local {
            missing.push(format!("that constraint {constraint_name} comes only from the parent"));
        }

        // The text of an exclusion has them.
        if let Some(options) = constraint.take("x_options").filter(|_| kind != "x") {
            text = with_options(&text, &options);
        }

        let line = format!("CONSTRAINT {quoted} {text}");

        match kind.as_str() {
            // The table it refers to may be this one.
            "f" => foreign_keys.push(format!("ALTER TABLE {full_name} ADD {line};")),
            // Not allowed in CREATE TABLE.
            _ if text.ends_with(" NOT VALID") => after.push(format!("ALTER TABLE {full_name} ADD {line};")),
            "p" | "u" | "x" | "c" => lines.push(line),
            _ => missing.push(format!("constraint {constraint_name}")),
        }

        if let Some(comment) = constraint.take("x_comment") {
            comments.push(format!("COMMENT ON CONSTRAINT {quoted} ON {full_name} IS {comment};"));
        }

        if let Some(comment) = constraint.take("x_index_comment") {
            comments.push(format!("COMMENT ON INDEX {}.{quoted} IS {comment};", quote(&schema)));
        }

        state_of_index(constraint, &constraint_name, &mut missing);
    }

    for mut index in indexes {
        // They are part of its text.
        index.take("x_options");
        let index_name = index.need("x_name")?;
        after.push(format!("{};", index.need("x_text")?));

        if let Some(comment) = index.take("x_comment") {
            comments.push(format!(
                "COMMENT ON INDEX {}.{} IS {comment};",
                quote(&schema),
                quote(&index_name)
            ));
        }

        state_of_index(index, &index_name, &mut missing);
    }

    after.extend(foreign_keys);

    if partition {
        let (Some(parent), Some(bound)) = (parents.first(), bound) else {
            return Err(refuse("a partition that is being detached"));
        };
        after.push(format!("ALTER TABLE {parent} ATTACH PARTITION {full_name} {bound};"));
    }

    if adopted {
        after.extend(
            parents
                .iter()
                .map(|parent| format!("ALTER TABLE {full_name} INHERIT {parent};")),
        );
    }

    after.extend(last);
    after.extend(comments);

    let inherited = if inherits {
        format!(" INHERITS ({})", parents.join(", "))
    } else {
        String::new()
    };
    let mut script = left_out(&missing);

    for statement in before {
        script.push_str(&format!("{statement}\n\n"));
    }

    script.push_str(&format!(
        "CREATE {unlogged}TABLE {full_name} {}{inherited}{}{options};\n",
        in_brackets(&lines),
        key.unwrap_or_default()
    ));

    for statement in after {
        script.push_str(&format!("\n{statement}\n"));
    }

    Ok(script)
}

/// Puts the options of a key before what can follow them.
fn with_options(text: &str, options: &str) -> String {
    let mut key = text;

    for word in [" INITIALLY DEFERRED", " DEFERRABLE"] {
        key = key.strip_suffix(word).unwrap_or(key);
    }

    format!("{key} WITH ({options}){}", &text[key.len()..])
}

fn postgres_column(
    column: &mut CatalogRow,
    schema: &str,
    table: &str,
    name: &str,
    identity: Option<CatalogRow>,
    missing: &mut Vec<String>,
) -> DbResult<String> {
    let quote = |name: &str| Engine::Postgres.quote_ident(name);
    let mut line = format!("{} {}", quote(name), column.need("x_type")?);

    if let Some(collation) = column.take("x_collation") {
        line.push_str(&format!(" COLLATE {collation}"));
    }

    let default = column.take("x_default");

    match column.text("attgenerated").as_str() {
        "" => line.extend(default.map(|text| format!(" DEFAULT {text}"))),
        kind => {
            let text = default.ok_or_else(|| DbError::new(MAY_NOT_READ))?;
            let kind = match kind {
                "s" => "STORED",
                "v" => "VIRTUAL",
                _ => return Err(refuse("a table with a new kind of generated column")),
            };
            line.push_str(&format!(" GENERATED ALWAYS AS ({text}) {kind}"));
        }
    }

    // From version 17 a partition gets it from its parent.
    let from_parent = column.is("x_parent_identity");

    match column.text("attidentity").as_str() {
        "" => {}
        _ if from_parent => {}
        kind => {
            let sequence = Sequence::read(identity.ok_or_else(|| DbError::new(MAY_NOT_READ))?)?;

            // It has the type of the column, unless somebody changed it.
            if sequence.changed_type {
                missing.push(format!("type {} of the sequence of column {name}", sequence.kind));
            }

            let always = if kind == "a" { "ALWAYS" } else { "BY DEFAULT" };
            let own_name = if sequence.schema == schema && sequence.name == format!("{table}_{name}_seq") {
                String::new()
            } else {
                format!(" SEQUENCE NAME {}", sequence.full_name)
            };
            let options = format!("{own_name}{}", sequence.options);
            line.push_str(&format!(" GENERATED {always} AS IDENTITY"));

            if !options.is_empty() {
                line.push_str(&format!(" ({})", options.trim_start()));
            }
        }
    }

    if column.is("attnotnull") {
        // From version 18 it is a constraint with a name.
        if let Some(own) = column
            .take("x_not_null_name")
            .filter(|own| *own != format!("{table}_{name}_not_null"))
        {
            line.push_str(&format!(" CONSTRAINT {}", quote(&own)));
        }

        line.push_str(" NOT NULL");

        if column.is("x_not_null_no_inherit") {
            line.push_str(" NO INHERIT");
        }

        if column.is("x_not_null_not_valid") {
            missing.push(format!("NOT VALID of the not-null constraint of {name}"));
        }
    }

    Ok(line)
}

/// The default and NOT NULL of an inherited column, where they are not those of
/// the parent.
fn changes_of_inherited(
    column: &mut CatalogRow,
    table: &str,
    default_name: &str,
    quoted: &str,
    missing: &mut Vec<String>,
) -> Vec<String> {
    let change = |what: String| format!("ALTER TABLE ONLY {table} ALTER COLUMN {quoted} {what};");
    let mut changes = Vec::new();
    let (own, parent) = (column.take("x_default"), column.take("x_parent_default"));

    if own != parent {
        match own {
            _ if !column.peek("attgenerated").is_empty() => missing.push(format!("the expression of column {quoted}")),
            Some(text) => changes.push(change(format!("SET DEFAULT {text}"))),
            None => changes.push(change("DROP DEFAULT".to_owned())),
        }
    }

    let parent_not_null = column.is("x_parent_not_null");
    let parent_name = column.take("x_parent_not_null_name");
    // Before version 18 the server does not say whose it is.
    let own_not_null = column
        .take("x_not_null_local")
        .map_or(!parent_not_null, |local| local == "true");

    let not_null = column.is("attnotnull");

    if parent_not_null && !not_null {
        changes.push(change("DROP NOT NULL".to_owned()));
    }

    if not_null && own_not_null {
        if parent_not_null && column.peek("x_not_null_name") != parent_name.as_deref().unwrap_or_default() {
            missing.push(format!("the name of the not-null constraint of column {quoted}"));
        }

        let name = column.take("x_not_null_name").filter(|name| name != default_name);
        let no_inherit = column.is("x_not_null_no_inherit");

        if !parent_not_null && (name.is_some() || no_inherit) {
            changes.push(format!(
                "ALTER TABLE ONLY {table} ADD CONSTRAINT {} NOT NULL {quoted}{};",
                Engine::Postgres.quote_ident(name.as_deref().unwrap_or(default_name)),
                if no_inherit { " NO INHERIT" } else { "" }
            ));
        } else {
            changes.push(change("SET NOT NULL".to_owned()));
        }
    }

    if !column.text("attidentity").is_empty() {
        missing.push(format!("the identity of column {quoted}"));
    }

    for name in ["x_type", "x_collation", "attgenerated"] {
        column.take(name);
    }

    changes
}

fn rest_of_column(mut column: CatalogRow, name: &str, missing: &mut Vec<String>) {
    let of = format!("column {name}");
    let storage = |code: &str| match code {
        "p" => "PLAIN",
        "e" => "EXTERNAL",
        "x" => "EXTENDED",
        "m" => "MAIN",
        _ => "of a new kind",
    };

    // Here 0 has a meaning: no statistics.
    if let Some(target) = column.take("attstattarget").filter(|target| target != "-1") {
        missing.push(format!("statistics target {target} of {of}"));
    }

    let (own, usual) = (column.text("attstorage"), column.text("x_storage"));

    if own != usual {
        missing.push(format!("storage {} of {of}", storage(&own)));
    }

    // Some servers keep a number of their own among the options.
    let options = column.text("attoptions");
    let options: Vec<String> = serde_json::from_str(&options).unwrap_or_else(|_| match options.as_str() {
        "" => Vec::new(),
        other => vec![other.to_owned()],
    });
    let options: Vec<String> = options.into_iter().filter(|o| !o.starts_with("pg_attver=")).collect();

    if !options.is_empty() {
        missing.push(format!("{} of {of}", options.join(", ")));
    }

    let ignored = [
        "attrelid",
        "atttypid",
        "attlen",
        "attnum",
        "attcacheoff",
        "atttypmod",
        "attndims",
        "attbyval",
        "attalign",
        "atthasdef",
        "atthasmissing",
        "attmissingval",
        "attinhcount",
        "attcollation",
        "attacl",
        "x_not_null_name",
        "x_not_null_no_inherit",
        "x_not_null_not_valid",
        "x_not_null_local",
        "x_parent_default",
        "x_parent_not_null",
        "x_parent_not_null_name",
        "x_parent_identity",
    ];
    column.rest(&of, &ignored, &[], missing);
}

/// What an index has beside its text.
fn state_of_index(mut index: CatalogRow, name: &str, missing: &mut Vec<String>) {
    if index.is("x_invalid") {
        missing.push(format!("the invalid state of index {name}"));
    }

    if index.is("x_clustered") {
        missing.push(format!("the CLUSTER mark of index {name}"));
    }

    if let Some(space) = index.take("x_space") {
        missing.push(format!("tablespace {space} of index {name}"));
    }

    index.rest(&format!("index {name}"), &[], &[], missing);
}

struct Sequence {
    schema: String,
    name: String,
    full_name: String,
    kind: String,
    unlogged: &'static str,
    changed_type: bool,
    /// Only what is not the usual value, each with a space before it.
    options: String,
}

impl Sequence {
    fn read(mut row: CatalogRow) -> DbResult<Self> {
        let kind = row.need("x_type")?;
        let mut number = |name: &str| -> DbResult<i64> {
            row.need(name)?
                .parse()
                .map_err(|_| DbError::new("The server gave an unexpected answer."))
        };
        let (start, increment) = (number("seqstart")?, number("seqincrement")?);
        let (min, max, cache) = (number("seqmin")?, number("seqmax")?, number("seqcache")?);
        let (lowest, highest) = match kind.as_str() {
            "smallint" => (i16::MIN.into(), i16::MAX.into()),
            "integer" => (i32::MIN.into(), i32::MAX.into()),
            _ => (i64::MIN, i64::MAX),
        };
        let (usual_min, usual_max) = if increment < 0 { (lowest, -1) } else { (1, highest) };
        let usual_start = if increment < 0 { max } else { min };
        let mut options = String::new();

        for (words, value, usual) in [
            ("START WITH", start, usual_start),
            ("INCREMENT BY", increment, 1),
            ("MINVALUE", min, usual_min),
            ("MAXVALUE", max, usual_max),
            ("CACHE", cache, 1),
        ] {
            if value != usual {
                options.push_str(&format!(" {words} {value}"));
            }
        }

        if row.is("seqcycle") {
            options.push_str(" CYCLE");
        }

        let (schema, name) = (row.need("x_schema")?, row.need("x_name")?);
        let quote = |name: &str| Engine::Postgres.quote_ident(name);
        Ok(Self {
            changed_type: row.need("x_column_type")? != kind,
            full_name: format!("{}.{}", quote(&schema), quote(&name)),
            schema,
            name,
            kind,
            unlogged: if row.text("x_persistence") == "u" {
                "UNLOGGED "
            } else {
                ""
            },
            options,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(json: &str) -> CatalogRow {
        CatalogRow::from_json(json).unwrap()
    }

    fn sql_server_table() -> SqlServerTable {
        SqlServerTable {
            schema: "dbo".into(),
            name: "a]b".into(),
            table: row(r#"{"name": "a]b", "object_id": 5, "uses_ansi_nulls": true, "data_retention_period": -1}"#),
            columns: vec![row(
                r#"{"name": "id", "column_id": 1, "x_type": "int", "is_nullable": false, "default_object_id": 0}"#,
            )],
            ..Default::default()
        }
    }

    fn postgres_table() -> PostgresTable {
        PostgresTable {
            schema: "public".into(),
            name: "t".into(),
            table: row(
                r#"{"relname": "t", "relkind": "r", "relpersistence": "p", "relreplident": "d", "x_access": "heap"}"#,
            ),
            columns: vec![row(
                r#"{"attname": "id", "x_type": "integer", "attnotnull": true, "attislocal": true, "attgenerated": "",
                    "attstorage": "p", "x_storage": "p"}"#,
            )],
            ..Default::default()
        }
    }

    #[test]
    fn writes_a_plain_table() {
        assert_eq!(
            sql_server(sql_server_table()).unwrap(),
            "CREATE TABLE [dbo].[a]]b] (\n    [id] int NOT NULL\n);\n"
        );
        assert_eq!(
            postgres(postgres_table()).unwrap(),
            "CREATE TABLE \"public\".\"t\" (\n    \"id\" integer NOT NULL\n);\n"
        );
    }

    #[test]
    fn names_settings_it_does_not_know() {
        let mut source = sql_server_table();
        source.table.0.insert("is_new".into(), "1".into());
        source.table.0.insert("is_new_desc".into(), "NEW".into());
        source.table.0.insert("is_off".into(), "0".into());
        source.columns[0]
            .0
            .insert("shape".into(), "round\r\nDROP TABLE x".into());
        let script = sql_server(source).unwrap();
        assert_eq!(
            script.lines().next().unwrap(),
            "-- Not in this script: is_new = 1 of the table, shape = round  DROP TABLE x of column id"
        );

        let mut source = postgres_table();
        source.table.0.insert("relnew".into(), "x".into());
        source.columns[0].0.insert("attnew".into(), "true".into());
        let script = postgres(source).unwrap();
        assert!(script.starts_with("-- Not in this script: relnew = x of the table, attnew = true of column id\n"));
    }

    #[test]
    fn puts_the_options_of_a_key_in_their_place() {
        assert_eq!(with_options("PRIMARY KEY (a)", "x='1'"), "PRIMARY KEY (a) WITH (x='1')");
        assert_eq!(
            with_options("UNIQUE (a) DEFERRABLE INITIALLY DEFERRED", "x='1'"),
            "UNIQUE (a) WITH (x='1') DEFERRABLE INITIALLY DEFERRED"
        );
        assert_eq!(
            with_options("UNIQUE (a) DEFERRABLE", "x='1'"),
            "UNIQUE (a) WITH (x='1') DEFERRABLE"
        );
    }

    #[test]
    fn names_the_collation_of_an_alias_type() {
        let mut source = sql_server_table();
        source.columns = vec![row(
            r#"{"name": "b", "column_id": 1, "x_type": "al", "x_type_schema": "dbo", "x_user_type": true,
            "x_base_type": "varchar", "is_ansi_padded": true, "is_nullable": true, "collation_name": "Old_CI", "x_database_collation": "New_CI"}"#,
        )];
        let script = sql_server(source).unwrap();
        assert!(
            script.starts_with("-- Not in this script: collation Old_CI of column b\n"),
            "{script}"
        );
        assert!(script.contains("[b] [dbo].[al] NULL"), "{script}");
    }

    #[test]
    fn refuses_what_it_cannot_see_or_write() {
        // The server gives NULL for a text that the user may not read.
        let mut source = sql_server_table();
        source.defaults = vec![row(r#"{"name": "d", "parent_column_id": 1, "definition": null}"#)];
        assert_eq!(sql_server(source).unwrap_err().message, MAY_NOT_READ);

        // A default without its column.
        let mut source = sql_server_table();
        source.defaults = vec![row(r#"{"name": "d", "parent_column_id": 9, "definition": "((1))"}"#)];
        assert_eq!(sql_server(source).unwrap_err().message, MAY_NOT_READ);

        let mut source = sql_server_table();
        source.checks = vec![row(r#"{"name": "c", "definition": null}"#)];
        assert_eq!(sql_server(source).unwrap_err().message, MAY_NOT_READ);

        let mut source = sql_server_table();
        source.foreign_keys = vec![row(
            r#"{"name": "f", "object_id": 7, "x_ref_schema": "dbo", "x_ref_table": "o"}"#,
        )];
        assert_eq!(sql_server(source).unwrap_err().message, MAY_NOT_READ);

        for setting in [
            "is_memory_optimized",
            "temporal_type",
            "is_external",
            "is_node",
            "is_filetable",
            "ledger_type",
        ] {
            let mut source = sql_server_table();
            source.table.0.insert(setting.into(), "1".into());
            let message = sql_server(source).unwrap_err().message;
            assert!(message.starts_with("DBFinch cannot write"), "{setting}: {message}");
        }

        for (setting, value) in [
            ("relkind", "f"),
            ("relpersistence", "t"),
            ("reloftype", "77"),
            ("relispartition", "true"),
        ] {
            let mut source = postgres_table();
            source.table.0.insert(setting.into(), value.into());
            let message = postgres(source).unwrap_err().message;
            assert!(message.starts_with("DBFinch cannot write"), "{setting}: {message}");
        }

        let mut source = postgres_table();
        source.columns[0].0.insert("attgenerated".into(), "s".into());
        assert_eq!(postgres(source).unwrap_err().message, MAY_NOT_READ);
    }
}
