//! A table script must make the same table. The scripts of before and after are
//! compared, and also the rows of the system tables, which show what the script
//! forgets both times.

use dbfinch::config::Engine;
use dbfinch::db::{ConnectRequest, DbClient, ScriptOf};
use serde_json::Value;

use super::{refused, round_trip};
use crate::common::*;

/// Rows of system tables, without numbers and times that are new each time.
async fn raw_rows(client: &mut DbClient, sql: &str, drop: &[&str]) -> Vec<Value> {
    let found = run(client, sql).await;
    let table = &found.results[0].table;
    (0..table.row_count())
        .map(|row| {
            let text = table.get(row, 0).expect("a row");
            let mut value: Value = serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"));
            let object = value.as_object_mut().unwrap();
            object.retain(|name, _| !drop.contains(&name.as_str()));

            // The server makes up another name.
            if object.get("is_system_named") == Some(&Value::Bool(true))
                || object
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.contains("__"))
            {
                object.remove("name");
            }

            // A server's own number.
            if let Some(Value::Array(options)) = object.get_mut("attoptions") {
                options.retain(|o| !o.as_str().unwrap_or_default().starts_with("pg_attver="));
            }

            value
        })
        .collect()
}

async fn raw_table(client: &mut DbClient, engine: Engine, name: &str) -> Vec<Value> {
    let mut all = Vec::new();

    if engine == Engine::SqlServer {
        let id = format!("OBJECT_ID(N'{}')", name.replace('\'', "''"));
        let drop = [
            "object_id",
            "parent_object_id",
            "default_object_id",
            "constraint_object_id",
            "referenced_object_id",
            "create_date",
            "modify_date",
            "partition_id",
            "hobt_id",
            "rows",
        ];

        for (view, own, order) in [
            ("tables", "object_id", "name"),
            ("columns", "object_id", "column_id"),
            ("computed_columns", "object_id", "column_id"),
            ("default_constraints", "parent_object_id", "parent_column_id"),
            ("check_constraints", "parent_object_id", "definition"),
            ("key_constraints", "parent_object_id", "unique_index_id"),
            ("indexes", "object_id", "index_id"),
            ("index_columns", "object_id", "index_id, index_column_id"),
            ("foreign_keys", "parent_object_id", "name"),
            (
                "foreign_key_columns",
                "parent_object_id",
                "OBJECT_NAME(constraint_object_id), constraint_column_id",
            ),
            ("identity_columns", "object_id", "column_id"),
            ("partitions", "object_id", "index_id"),
        ] {
            // A `sql_variant` does not go into JSON.
            let what = if view == "identity_columns" {
                "CAST(x.seed_value AS bigint) AS seed, CAST(x.increment_value AS bigint) AS step, x.is_not_for_replication"
            } else {
                "x.*"
            };
            let sql = format!(
                "SELECT (SELECT {what} FOR JSON PATH, WITHOUT_ARRAY_WRAPPER) FROM sys.{view} x WHERE x.{own} = {id} ORDER BY {order}"
            );
            all.extend(raw_rows(client, &sql, &drop).await);
        }

        let sql = format!(
            "SELECT (SELECT p.index_id, s.no_recompute FOR JSON PATH, WITHOUT_ARRAY_WRAPPER) \
             FROM sys.partitions p LEFT JOIN sys.stats s ON s.object_id = p.object_id AND s.stats_id = p.index_id \
             WHERE p.object_id = {id} ORDER BY p.index_id"
        );
        all.extend(raw_rows(client, &sql, &[]).await);
    } else {
        let id = format!("'{}'::regclass", name.replace('\'', "''"));
        let drop = [
            "oid",
            "relfilenode",
            "reltoastrelid",
            "reltype",
            "relfrozenxid",
            "relminmxid",
            "relpages",
            "reltuples",
            "relallvisible",
            "relallfrozen",
            "relpartbound",
            "attrelid",
            "attcacheoff",
            // How rows from before a new column are read.
            "atthasmissing",
            "attmissingval",
            "adrelid",
            "adbin",
            "indexrelid",
            "indrelid",
            "indexprs",
            "indpred",
            "indcheckxmin",
            "conrelid",
            "conindid",
            "confrelid",
            "conparentid",
            // The text has it for checks. For a key it only says how the key came
            // to the partition.
            "connoinherit",
            "conbin",
            "seqrelid",
            "relhastriggers",
            // It stays when the last child is gone.
            "relhassubclass",
        ];

        for sql in [
            format!(
                "SELECT to_jsonb(c) || jsonb_build_object('bound', pg_get_expr(relpartbound, oid), 'toast', \
                   (SELECT reloptions FROM pg_class t WHERE t.oid = c.reltoastrelid)) FROM pg_class c WHERE oid = {id}"
            ),
            format!("SELECT to_jsonb(a) FROM pg_attribute a WHERE attrelid = {id} AND attnum > 0 ORDER BY attnum"),
            format!(
                "SELECT to_jsonb(d) || jsonb_build_object('text', pg_get_expr(adbin, adrelid)) FROM pg_attrdef d \
                 WHERE adrelid = {id} ORDER BY adnum"
            ),
            format!(
                "SELECT to_jsonb(k) || jsonb_build_object('text', pg_get_constraintdef(oid), 'child', conparentid <> 0) \
                 FROM pg_constraint k WHERE conrelid = {id} ORDER BY contype, conname"
            ),
            format!(
                "SELECT to_jsonb(x) || jsonb_build_object('text', pg_get_indexdef(indexrelid), 'options', i.reloptions, \
                   'child', i.relispartition) \
                 FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid WHERE indrelid = {id} ORDER BY i.relname"
            ),
            format!(
                "SELECT to_jsonb(s) || jsonb_build_object('name', c.oid::regclass::text, 'kept', c.relpersistence, 'tie', d.deptype) \
                 FROM pg_depend d JOIN pg_sequence s ON s.seqrelid = d.objid JOIN pg_class c ON c.oid = d.objid \
                 WHERE d.refobjid = {id} AND d.deptype IN ('a', 'i') ORDER BY c.relname"
            ),
            format!(
                "SELECT jsonb_build_object('place', d.objsubid, 'text', d.description) FROM pg_description d \
                 WHERE d.objoid = {id} OR d.objoid IN (SELECT oid FROM pg_constraint WHERE conrelid = {id}) \
                   OR d.objoid IN (SELECT indexrelid FROM pg_index WHERE indrelid = {id}) \
                   OR d.objoid IN (SELECT objid FROM pg_depend WHERE refobjid = {id} AND deptype IN ('a', 'i')) ORDER BY d.objsubid, d.description"
            ),
            format!(
                "SELECT jsonb_build_object('parent', inhparent::regclass::text, 'place', inhseqno) FROM pg_inherits \
                 WHERE inhrelid = {id} ORDER BY inhseqno"
            ),
        ] {
            all.extend(raw_rows(client, &sql, &drop).await);
        }
    }

    assert!(!all.is_empty(), "{name}: nothing to compare");
    all
}

/// Runs a script whose table is not quite the same.
async fn round_trip_once(client: &mut DbClient, schema: &str, object: &ScriptOf) -> String {
    let script = client.create_script(schema, object).await.unwrap();
    let name = Engine::Postgres.quote_ident(object.name());
    run(client, &format!("DROP TABLE {name}")).await;
    run(client, &script).await;
    script
}

/// Makes a table, then makes it again from its script. Returns the script.
async fn same_again(client: &mut DbClient, engine: Engine, schema: &str, table: &str) -> String {
    let name = format!("{}.{}", engine.quote_ident(schema), engine.quote_ident(table));
    let before = raw_table(client, engine, &name).await;
    let object = ScriptOf::Table(table.into());
    let script = round_trip(client, schema, &object, &format!("DROP TABLE {name}")).await;
    let after = raw_table(client, engine, &name).await;

    for (index, (old, new)) in before.iter().zip(&after).enumerate() {
        assert_eq!(old, new, "row {index} of {name}\n{script}");
    }

    assert_eq!(before.len(), after.len(), "{name}\n{script}");
    script
}

pub async fn sql_server(request: &ConnectRequest) {
    let mut client = connect(request).await;

    for sql in [
        "CREATE SCHEMA [s ]]é]",
        "CREATE TYPE [s ]]é].[name ]]x] FROM nvarchar(30) NOT NULL",
        "CREATE TABLE dbo.s_target (a int NOT NULL, b nvarchar(10) NOT NULL, c int NOT NULL UNIQUE, CONSTRAINT target_pk PRIMARY KEY (a, b))",
        // Every type and most kinds of column.
        "CREATE TABLE [s ]]é].[t ]]é] ( \
           id bigint IDENTITY(-5,3) NOT FOR REPLICATION NOT NULL, \
           [n ]]é] nvarchar(20) COLLATE Latin1_General_BIN2 NULL CONSTRAINT [d ]]é] DEFAULT (N'日本; it''s'), \
           a tinyint, b smallint, c bit NOT NULL DEFAULT ((1)), d decimal(12,3), e numeric(5), f money, g smallmoney, h float, i real, \
           j date, k datetime, l datetime2(3), m datetime2, n time(0), o datetimeoffset(4), p smalldatetime, q char(3), r varchar(max), \
           s nchar(4), t nvarchar(max), u binary(8), v varbinary(max), w varbinary(20), x xml, y uniqueidentifier ROWGUIDCOL NOT NULL DEFAULT (newid()), \
           z sql_variant, aa hierarchyid, ab geography, ac rowversion, ad sysname NOT NULL, ad2 sysname COLLATE Latin1_General_BIN2 NULL, ae [s ]]é].[name ]]x], af text, \
           ah AS (a + b), ai AS (isnull(a, 0) * 2) PERSISTED NOT NULL, aj AS (upper([n ]]é])), \
           CONSTRAINT [pk ]]é] PRIMARY KEY NONCLUSTERED (id DESC) WITH (FILLFACTOR = 80, PAD_INDEX = ON), \
           CONSTRAINT uq UNIQUE CLUSTERED (b, c DESC) WITH (IGNORE_DUP_KEY = ON, DATA_COMPRESSION = PAGE), \
           CONSTRAINT [ck ]]é] CHECK (a > 1 AND [n ]]é] <> N'é;'), CHECK (b < 100))",
        "CREATE INDEX plain ON [s ]]é].[t ]]é] (j, k DESC) INCLUDE (l, m) WHERE j IS NOT NULL \
           WITH (ALLOW_ROW_LOCKS = OFF, ALLOW_PAGE_LOCKS = OFF, STATISTICS_NORECOMPUTE = ON, OPTIMIZE_FOR_SEQUENTIAL_KEY = ON, DATA_COMPRESSION = ROW)",
        "CREATE UNIQUE INDEX one ON [s ]]é].[t ]]é] (ai, id)",
        "CREATE NONCLUSTERED COLUMNSTORE INDEX wide ON [s ]]é].[t ]]é] (a, b, d) WHERE a > 1 WITH (COMPRESSION_DELAY = 10)",
        "CREATE INDEX off_now ON [s ]]é].[t ]]é] (d)",
        "ALTER INDEX off_now ON [s ]]é].[t ]]é] DISABLE",
        "ALTER TABLE [s ]]é].[t ]]é] SET (LOCK_ESCALATION = AUTO)",
        // Foreign keys and the states of constraints.
        "CREATE TABLE dbo.s_child (id int PRIMARY KEY, b nvarchar(10), a int, up int, c int, \
           CONSTRAINT s_two FOREIGN KEY (a, b) REFERENCES dbo.s_target (a, b) ON DELETE SET NULL ON UPDATE CASCADE, \
           CONSTRAINT s_self FOREIGN KEY (up) REFERENCES dbo.s_child (id), \
           FOREIGN KEY (c) REFERENCES dbo.s_target (c) NOT FOR REPLICATION, CONSTRAINT s_odd CHECK NOT FOR REPLICATION (a > 0))",
        "ALTER TABLE dbo.s_child WITH NOCHECK ADD CONSTRAINT s_late CHECK (a < 100), CONSTRAINT s_gone CHECK (a <> 50)",
        "ALTER TABLE dbo.s_child NOCHECK CONSTRAINT s_gone",
        "ALTER TABLE dbo.s_child NOCHECK CONSTRAINT s_self",
        "CREATE TABLE dbo.s_xml (id int PRIMARY KEY WITH (XML_COMPRESSION = ON), x xml)",
        "CREATE TABLE dbo.s_xml_heap (x xml) WITH (XML_COMPRESSION = ON)",
        // Nothing can be added after these are off.
        "CREATE TABLE dbo.s_off (id int CONSTRAINT s_off_pk PRIMARY KEY, a int CONSTRAINT s_off_self REFERENCES dbo.s_off (id), \
           b int, INDEX s_off_a (a))",
        "ALTER TABLE dbo.s_off WITH NOCHECK ADD CONSTRAINT s_off_check CHECK (b > 0)",
        "ALTER INDEX s_off_pk ON dbo.s_off DISABLE",
        "CREATE TABLE dbo.s_off_2 (id int CONSTRAINT s_off_2_pk PRIMARY KEY NONCLUSTERED, a int CONSTRAINT s_off_2_self REFERENCES dbo.s_off_2 (id), \
           INDEX s_off_2_a CLUSTERED (a))",
        "ALTER INDEX s_off_2_pk ON dbo.s_off_2 DISABLE",
        "CREATE TABLE dbo.s_heap (a int, b varchar(5)) WITH (DATA_COMPRESSION = PAGE)",
        "CREATE TABLE dbo.s_stored (a int, b varchar(5), INDEX cci CLUSTERED COLUMNSTORE WITH (DATA_COMPRESSION = COLUMNSTORE_ARCHIVE))",
        "CREATE TABLE dbo.s_sparse (id int PRIMARY KEY, a int SPARSE, b varchar(5) SPARSE, everything xml COLUMN_SET FOR ALL_SPARSE_COLUMNS)",
    ] {
        run(&mut client, sql).await;
    }

    let engine = Engine::SqlServer;

    for (schema, table) in [
        ("s ]é", "t ]é"),
        ("dbo", "s_child"),
        ("dbo", "s_heap"),
        ("dbo", "s_xml"),
        ("dbo", "s_xml_heap"),
        ("dbo", "s_off"),
        ("dbo", "s_off_2"),
        ("dbo", "s_stored"),
        ("dbo", "s_sparse"),
    ] {
        let script = same_again(&mut client, engine, schema, table).await;
        assert!(script.starts_with("CREATE TABLE"), "nothing is missing: {script}");
    }

    for sql in [
        "CREATE TABLE dbo.s_busy (id int CONSTRAINT busy_pk PRIMARY KEY, a int MASKED WITH (FUNCTION = 'default()'), x xml, \
           g geometry, d datetime)",
        "CREATE TRIGGER dbo.[t\r\nDROP TABLE x] ON dbo.s_busy AFTER INSERT AS SELECT 1",
        "CREATE STATISTICS st ON dbo.s_busy (a)",
        "CREATE PRIMARY XML INDEX xi ON dbo.s_busy (x)",
        "CREATE SPATIAL INDEX si ON dbo.s_busy (g) WITH (BOUNDING_BOX = (0, 0, 1, 1))",
        "GRANT SELECT ON dbo.s_busy (a) TO reader",
        "EXEC sp_addextendedproperty 'about', 'x', 'SCHEMA', 'dbo', 'TABLE', 's_busy', 'COLUMN', 'a'",
        "CREATE DEFAULT dbo.old_default AS 5",
        "EXEC sp_bindefault 'dbo.old_default', 'dbo.s_busy.a'",
        "CREATE FUNCTION dbo.allowed(@a int) RETURNS table WITH SCHEMABINDING AS RETURN SELECT 1 AS ok",
        "CREATE SECURITY POLICY dbo.guard ADD FILTER PREDICATE dbo.allowed(id) ON dbo.s_busy",
        "ALTER TABLE dbo.s_busy SET (LOCK_ESCALATION = DISABLE)",
        "CREATE INDEX s_busy_a ON dbo.s_busy (a)",
        "INSERT INTO dbo.s_busy (id) VALUES (1)",
        "UPDATE STATISTICS dbo.s_busy s_busy_a WITH SAMPLE 50 PERCENT, PERSIST_SAMPLE_PERCENT = ON",
        "ADD SENSITIVITY CLASSIFICATION TO dbo.s_busy.a WITH (LABEL = 'secret')",
        "SET ANSI_PADDING OFF",
        "CREATE TYPE dbo.short FROM varchar(20)",
        "CREATE TABLE dbo.s_unpadded (a dbo.short)",
        "SET ANSI_PADDING ON",
        "CREATE TABLE dbo.s_period (id int PRIMARY KEY, a datetime2 GENERATED ALWAYS AS ROW START, b datetime2 GENERATED ALWAYS AS ROW END, \
           PERIOD FOR SYSTEM_TIME (a, b))",
        "EXEC sp_tableoption 'dbo.s_busy', 'large value types out of row', 1",
        "CREATE PARTITION FUNCTION script_f (int) AS RANGE LEFT FOR VALUES (10)",
        "CREATE PARTITION SCHEME script_s AS PARTITION script_f ALL TO ([PRIMARY])",
        "CREATE TABLE dbo.s_split (a int) ON script_s (a)",
        "CREATE TABLE dbo.s_timed (id int PRIMARY KEY, a datetime2 GENERATED ALWAYS AS ROW START, b datetime2 GENERATED ALWAYS AS ROW END, \
           PERIOD FOR SYSTEM_TIME (a, b)) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.s_timed_old))",
        "CREATE TABLE dbo.s_node (id int) AS NODE",
    ] {
        run(&mut client, sql).await;
    }

    let table = |name: &str| ScriptOf::Table(name.into());
    let busy = client.create_script("dbo", &table("s_busy")).await.unwrap();
    let first = busy.lines().next().unwrap();

    for wanted in [
        "-- Not in this script: ",
        "trigger t  DROP TABLE x",
        "statistics st",
        "index xi",
        "index si",
        "permissions",
        "extended properties",
        "the bound default of column a",
        "security policy guard",
        "is_masked = 1 of column a",
        "large_value_types_out_of_row = 1 of the table",
        "sensitivity classifications",
        "has_persisted_sample = 1 of statistics s_busy_a",
    ] {
        assert!(first.contains(wanted), "{wanted:?} is not in {first}");
    }

    assert!(busy.lines().nth(1).unwrap().starts_with("CREATE TABLE"), "{busy}");

    for (name, reason) in [
        ("s_split", "a partitioned table"),
        ("s_timed", "a temporal table"),
        ("s_timed_old", "a temporal table"),
        ("s_node", "a graph table"),
        ("s_period", "a SYSTEM_TIME period"),
        ("nothing", "no longer exists"),
    ] {
        refused(&mut client, "dbo", &table(name), reason).await;
    }

    let unpadded = client.create_script("dbo", &table("s_unpadded")).await.unwrap();
    assert!(
        unpadded.starts_with("-- Not in this script: ANSI_PADDING OFF of column a\n"),
        "{unpadded}"
    );

    // A user who may see the table but not all that hangs on it.
    assert!(!first.contains("may not see"), "{first}");
    run(&mut client, "GRANT VIEW DEFINITION ON dbo.s_busy TO reader").await;
    run(&mut client, "EXECUTE AS USER = 'reader'").await;
    let part = client.create_script("dbo", &table("s_busy")).await.unwrap();

    for hidden in ["security policies and permissions", "sensitivity classifications"] {
        assert!(part.contains(&format!("{hidden} that your user may not see")), "{part}");
    }

    run(&mut client, "REVERT").await;

    // With only SELECT the server hides the text of defaults and checks.
    run(&mut client, "GRANT SELECT ON dbo.s_child TO reader").await;
    run(&mut client, "EXECUTE AS USER = 'reader'").await;
    refused(&mut client, "dbo", &table("s_child"), "may not read this definition").await;
    run(&mut client, "REVERT").await;
}

pub async fn postgres(request: &ConnectRequest) {
    let mut client = connect(request).await;
    let version = run(
        &mut client,
        "SELECT current_setting('server_version_num')::int >= 180000",
    )
    .await;
    let new = version.cell(0, 0, 0).as_deref() == Some("true");
    let version = run(
        &mut client,
        "SELECT current_setting('server_version_num')::int < 170000",
    )
    .await;
    let old = version.cell(0, 0, 0).as_deref() == Some("true");

    for sql in [
        "DROP PUBLICATION IF EXISTS jbdb_scratch_pub",
        "DROP SCHEMA IF EXISTS \"s \"\"é\" CASCADE",
        "CREATE SCHEMA \"s \"\"é\"",
        // The values in the scripts must not depend on these.
        "SET datestyle TO 'SQL, DMY'",
        "SET intervalstyle TO 'sql_standard'",
        // The names in the scripts must not depend on this.
        "SET search_path TO \"s \"\"é\", public",
        "CREATE TYPE mood AS ENUM ('a b', 'c')",
        "CREATE COLLATION odd (provider = icu, locale = 'de')",
        "CREATE FUNCTION twice(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT $1 * 2'",
        "CREATE TABLE target (a int, b text, c int UNIQUE, PRIMARY KEY (a, b))",
        "CREATE TABLE \"t \"\"é\" ( \
           id bigint GENERATED ALWAYS AS IDENTITY (START WITH -5 INCREMENT BY -3 MINVALUE -100 CYCLE), \
           id2 smallint GENERATED BY DEFAULT AS IDENTITY (SEQUENCE NAME \"q \"\"é\" CACHE 5), \
           \"n \"\"é\" text COLLATE \"C\" DEFAULT '日本; it''s \\ x' NOT NULL, \
           s serial, bs bigserial, a int, b numeric(12,3), c numeric, d varchar(20) COLLATE odd, e char(3), f timestamp(3), g timestamptz, \
           h interval day to second(2), i int[], j mood DEFAULT 'a b', k jsonb DEFAULT '{}', l bytea DEFAULT '\\x00', m uuid, \
           n int GENERATED ALWAYS AS (a * 2) STORED, o int4range, p bit(3), q varbit(5), r time(0) with time zone, \
           u int DEFAULT twice(4), \
           CONSTRAINT \"pk \"\"é\" PRIMARY KEY (id) INCLUDE (a) WITH (fillfactor = 70), \
           CONSTRAINT uq UNIQUE (a, id2) DEFERRABLE INITIALLY DEFERRED, \
           CONSTRAINT ck CHECK (twice(a) > 1) NO INHERIT, CHECK (\"n \"\"é\" <> 'é;'), \
           CONSTRAINT ex EXCLUDE USING gist (o WITH &&) WHERE (a > 1)) \
         WITH (fillfactor = 60, autovacuum_enabled = false, toast.autovacuum_enabled = false)",
        "CREATE UNIQUE INDEX \"i \"\"é\" ON \"t \"\"é\" (lower(d), f DESC NULLS LAST) INCLUDE (g) WHERE a > 3",
        "CREATE INDEX gin_k ON \"t \"\"é\" USING gin (k jsonb_path_ops) WITH (fastupdate = off)",
        "ALTER TABLE \"t \"\"é\" ADD CONSTRAINT late CHECK (a < 100) NOT VALID",
        "ALTER TABLE \"t \"\"é\" ADD added int DEFAULT 5",
        "COMMENT ON TABLE \"t \"\"é\" IS 'it''s; \\ é'",
        "COMMENT ON COLUMN \"t \"\"é\".a IS E'two\\nlines'",
        "COMMENT ON CONSTRAINT ck ON \"t \"\"é\" IS 'c'",
        "COMMENT ON INDEX \"i \"\"é\" IS 'i'",
        "CREATE UNLOGGED TABLE child (id int PRIMARY KEY, b text, a int, up int REFERENCES child, c int, s serial)",
        "DROP TABLE child",
        "CREATE TABLE child (id int PRIMARY KEY, b text, a int, up int CONSTRAINT self REFERENCES child, c int, \
           CONSTRAINT two FOREIGN KEY (a, b) REFERENCES target (a, b) MATCH FULL ON DELETE SET NULL ON UPDATE CASCADE DEFERRABLE)",
        "ALTER TABLE child ADD CONSTRAINT late FOREIGN KEY (c) REFERENCES target (c) NOT VALID",
        "CREATE UNLOGGED TABLE quick (id serial PRIMARY KEY, a int GENERATED ALWAYS AS IDENTITY)",
        "CREATE TABLE empty ()",
        "CREATE TABLE dated (d date DEFAULT '2020-02-01', i interval DEFAULT 'P-1DT-2H', CHECK (d > '2020-02-01'))",
        "CREATE TABLE marked (id int CONSTRAINT marked_pk PRIMARY KEY, s serial, a int, UNIQUE (a) WITH (fillfactor = 50) DEFERRABLE INITIALLY DEFERRED)",
        "COMMENT ON INDEX marked_pk IS 'on the index'",
        "COMMENT ON SEQUENCE marked_s_seq IS 'on the sequence'",
        "CREATE TABLE lonely_3 (a int, b int, PRIMARY KEY (a) WITH (fillfactor = 70)) PARTITION BY RANGE (a)",
        // Partitions, one of them with its columns in another order.
        "CREATE TABLE parted (a int NOT NULL, b text DEFAULT 'x', c int, PRIMARY KEY (a), CHECK (c > 0), FOREIGN KEY (c) REFERENCES target (c)) \
         PARTITION BY RANGE (a)",
        "CREATE INDEX by_b ON parted (b)",
        "CREATE TABLE lonely (a int, b text COLLATE \"C\", c int PRIMARY KEY) PARTITION BY LIST (c)",
        "CREATE TABLE lonely_2 (a int, b text, CHECK (a > 0)) PARTITION BY RANGE (lower(b) COLLATE \"C\", a)",
        "CREATE INDEX lonely_i ON lonely_2 (a)",
    ] {
        run(&mut client, sql).await;
    }

    for sql in [
        "CREATE TABLE part_1 PARTITION OF parted (b DEFAULT 'y', CONSTRAINT own CHECK (a <> 5)) FOR VALUES FROM (0) TO (10)",
        "CREATE INDEX part_own ON part_1 (c)",
        "CREATE TABLE part_2 (c int, extra int, b text, a int NOT NULL, CONSTRAINT parted_c_check CHECK (c > 0))",
        "ALTER TABLE part_2 DROP COLUMN extra",
        "ALTER TABLE parted ATTACH PARTITION part_2 FOR VALUES FROM (10) TO (20)",
        "CREATE TABLE part_3 PARTITION OF parted DEFAULT PARTITION BY HASH (a)",
        "CREATE TABLE part_4 PARTITION OF part_3 FOR VALUES WITH (MODULUS 2, REMAINDER 1)",
        "CREATE TABLE mother (a int NOT NULL, b text DEFAULT 'x', c int, CONSTRAINT m CHECK (a > 0), CONSTRAINT mine CHECK (c > 0) NO INHERIT)",
        "CREATE TABLE daughter (d int, CONSTRAINT own CHECK (d > 0)) INHERITS (mother)",
        "ALTER TABLE daughter ALTER b SET DEFAULT 'y', ALTER c SET NOT NULL",
        "CREATE TABLE second (c int, a int) INHERITS (mother, target)",
        "ALTER TABLE second ALTER b DROP DEFAULT",
        // These had their columns before they had a parent.
        "CREATE TABLE late_1 (x int, b text DEFAULT 'z', a int NOT NULL, c int, CONSTRAINT m CHECK (a > 0))",
        "ALTER TABLE late_1 INHERIT mother",
        "CREATE TABLE late_2 (c int, b text, a int NOT NULL, CONSTRAINT m CHECK (a > 0))",
        "ALTER TABLE late_2 INHERIT mother",
        "CREATE TABLE adopting (a int, b int, CONSTRAINT parent_fk FOREIGN KEY (b) REFERENCES target (c)) PARTITION BY LIST (a)",
        "CREATE TABLE adopted (a int, b int, CONSTRAINT my_fk FOREIGN KEY (b) REFERENCES target (c))",
        "ALTER TABLE adopting ATTACH PARTITION adopted FOR VALUES IN (1)",
        "CREATE TABLE adopted_2 PARTITION OF adopting FOR VALUES IN (2)",
        "COMMENT ON CONSTRAINT parent_fk ON adopted_2 IS 'of the partition'",
        "CREATE TABLE numbered (id int GENERATED ALWAYS AS IDENTITY, a int)",
        "CREATE TABLE numbered_1 (id int GENERATED BY DEFAULT AS IDENTITY (START 50), z int) INHERITS (numbered)",
        "CREATE TABLE numbered_2 (z int, a int, id int GENERATED ALWAYS AS IDENTITY)",
        "ALTER TABLE numbered_2 INHERIT numbered",
        "CREATE TABLE doubled (a int, g int GENERATED ALWAYS AS (a * 2) STORED)",
        "CREATE TABLE doubled_1 (a int, g int GENERATED ALWAYS AS (a * 2) STORED, z int)",
        "ALTER TABLE doubled_1 INHERIT doubled",
        "CREATE TABLE doubled_2 (g int, z int) INHERITS (doubled)",
        "COMMENT ON CONSTRAINT m ON daughter IS 'of the parent'",
        "CREATE TABLE dates (d date) PARTITION BY RANGE (d)",
        "CREATE TABLE dates_1 PARTITION OF dates FOR VALUES FROM ('2020-02-01') TO ('2020-03-01')",
        "CREATE TABLE third (b text, d int) INHERITS (mother)",
        "ALTER TABLE third ALTER b DROP DEFAULT",
    ] {
        run(&mut client, sql).await;
    }

    if !new {
        // From version 18 a child cannot do this.
        for sql in [
            "CREATE TABLE loose () INHERITS (mother)",
            "ALTER TABLE loose ALTER a DROP NOT NULL",
            "CREATE TABLE loose_2 (a int) INHERITS (mother)",
            "ALTER TABLE loose_2 ALTER a DROP NOT NULL",
        ] {
            run(&mut client, sql).await;
        }
    }

    if old {
        // From version 17 such a table cannot be attached.
        for sql in [
            "CREATE TABLE counted (id int NOT NULL, b int) PARTITION BY LIST (b)",
            "CREATE TABLE counted_1 (id int GENERATED ALWAYS AS IDENTITY, b int)",
            "ALTER TABLE counted ATTACH PARTITION counted_1 FOR VALUES IN (1)",
        ] {
            run(&mut client, sql).await;
        }
    } else {
        for sql in [
            "CREATE TABLE counted (id int GENERATED ALWAYS AS IDENTITY, b int) PARTITION BY LIST (b)",
            "CREATE TABLE counted_1 PARTITION OF counted FOR VALUES IN (1)",
        ] {
            run(&mut client, sql).await;
        }
    }

    if new {
        for sql in [
            "CREATE TABLE noted (a int NOT NULL)",
            "COMMENT ON CONSTRAINT noted_a_not_null ON noted IS 'why'",
            "CREATE TABLE renamed (CONSTRAINT own_nn NOT NULL a) INHERITS (mother)",
            "COMMENT ON CONSTRAINT own_nn ON renamed IS 'why'",
            "CREATE TABLE eighteen (a int CONSTRAINT \"nn é\" NOT NULL NO INHERIT, b int GENERATED ALWAYS AS (a + 1) VIRTUAL, \
               c int, d daterange, r int4range, CONSTRAINT soft CHECK (a > 1) NOT ENFORCED, PRIMARY KEY (r, d WITHOUT OVERLAPS))",
            "CREATE TABLE fourth (d int) INHERITS (mother)",
            "ALTER TABLE fourth ADD CONSTRAINT \"my é\" NOT NULL c NO INHERIT, ALTER a SET NOT NULL",
        ] {
            run(&mut client, sql).await;
        }
    }

    let schema = "s \"é";
    let mut tables = vec![
        "t \"é",
        "child",
        "quick",
        "empty",
        "lonely",
        "lonely_2",
        "lonely_3",
        "dated",
        "marked",
        "dates_1",
        "late_1",
        "late_2",
        "adopted",
        "counted_1",
        "adopted_2",
        "numbered_1",
        "numbered_2",
        "doubled_1",
        "doubled_2",
        "part_1",
        "part_4",
        "daughter",
        "second",
        "third",
    ];
    tables.extend(["eighteen", "fourth"].iter().filter(|_| new));
    tables.extend(["noted"].iter().filter(|_| new));
    tables.extend(["loose", "loose_2"].iter().filter(|_| !new));

    for table in tables {
        let script = same_again(&mut client, Engine::Postgres, schema, table).await;
        assert!(!script.starts_with("--"), "nothing is missing: {script}");
    }

    // They mean the same to every session.
    for (table, wanted) in [
        ("dated", "DEFAULT '2020-02-01'::date"),
        ("dated", "CHECK ((d > '2020-02-01'::date))"),
        ("dated", "DEFAULT '-1 days -02:00:00'::interval"),
        ("dates_1", "FROM ('2020-02-01') TO ('2020-03-01')"),
    ] {
        let object = ScriptOf::Table(table.into());
        let script = client.create_script(schema, &object).await.unwrap();
        assert!(script.contains(wanted), "{wanted} is not in {script}");
    }

    // What a new table cannot have the same is said.
    for sql in [
        "CREATE TABLE father (b text DEFAULT 'other')",
        "CREATE TABLE pair_of () INHERITS (mother)",
        "ALTER TABLE pair_of INHERIT father",
        "CREATE TABLE grown (d int) INHERITS (father)",
        "ALTER TABLE father ADD late int",
    ] {
        run(&mut client, sql).await;
    }

    for (table, wanted) in [
        ("pair_of", "that column b comes only from its parents"),
        ("grown", "the order of the columns"),
    ] {
        let object = ScriptOf::Table(table.into());
        let script = round_trip_once(&mut client, schema, &object).await;
        assert!(
            script.starts_with(&format!("-- Not in this script: {wanted}\nCREATE TABLE")),
            "{script}"
        );
    }

    if new {
        let object = ScriptOf::Table("renamed".into());
        let script = round_trip_once(&mut client, schema, &object).await;
        let lost = "-- Not in this script: the name of the not-null constraint of column \"a\"\n";
        assert!(script.starts_with(lost), "{script}");
        assert!(
            script.contains("COMMENT ON CONSTRAINT \"mother_a_not_null\""),
            "{script}"
        );
    }

    // A partition with partitions of its own, which the script does not make.
    let object = ScriptOf::Table("part_3".into());
    let third = client.create_script(schema, &object).await.unwrap();
    assert!(
        third.starts_with("-- Not in this script: partitions of this table\nCREATE TABLE"),
        "{third}"
    );
    run(&mut client, "DROP TABLE part_4").await;
    let script = same_again(&mut client, Engine::Postgres, schema, "part_3").await;
    assert!(script.contains(") PARTITION BY HASH (a);"), "{script}");
    assert!(
        script.contains("ATTACH PARTITION \"s \"\"é\".\"part_3\" DEFAULT;"),
        "{script}"
    );

    // The numbers of its columns have a gap, so only the scripts are compared.
    let object = ScriptOf::Table("part_2".into());
    let script = round_trip(&mut client, schema, &object, "DROP TABLE part_2").await;
    let place = |name: &str| script.find(&format!("\n    \"{name}\"")).expect(name);
    assert!(place("c") < place("b") && place("b") < place("a"), "{script}");

    for sql in [
        "CREATE FUNCTION nothing() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END'",
        "CREATE TABLE busy (id int PRIMARY KEY, a text, b text, c int, d serial, e bigint GENERATED ALWAYS AS IDENTITY, \
           up int REFERENCES busy)",
        "CREATE INDEX busy_i ON busy (lower(a))",
        "ALTER INDEX busy_i ALTER COLUMN 1 SET STATISTICS 100",
        "ALTER TABLE busy ALTER c SET STATISTICS 0",
        "ALTER SEQUENCE busy_e_seq AS integer",
        "CREATE PUBLICATION jbdb_scratch_pub FOR TABLE busy",
        "ALTER TABLE busy DISABLE TRIGGER ALL",
        "ALTER TABLE busy OWNER TO pg_monitor",
        "CREATE TRIGGER \"t\nDROP TABLE x\" AFTER INSERT ON busy EXECUTE FUNCTION nothing()",
        "CREATE RULE r AS ON DELETE TO busy DO INSTEAD NOTHING",
        "CREATE POLICY p ON busy",
        "ALTER TABLE busy ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY, REPLICA IDENTITY FULL",
        "CREATE STATISTICS st ON a, b FROM busy",
        "ALTER TABLE busy ALTER a SET STORAGE EXTERNAL, ALTER a SET (n_distinct = 5), ALTER b SET STATISTICS 50",
        "ALTER TABLE busy CLUSTER ON busy_pkey",
        "GRANT SELECT (a) ON busy TO PUBLIC",
        "CREATE TYPE pair AS (a int, b text)",
        "CREATE TABLE of_type OF pair",
    ] {
        run(&mut client, sql).await;
    }

    let table = |name: &str| ScriptOf::Table(name.into());
    let version = run(
        &mut client,
        "SELECT current_setting('server_version_num')::int >= 140000",
    )
    .await;
    let compresses = version.cell(0, 0, 0).as_deref() == Some("true");

    if compresses {
        run(&mut client, "ALTER TABLE busy ALTER b SET COMPRESSION pglz").await;
    }

    let busy = client.create_script(schema, &table("busy")).await.unwrap();
    let first = busy.lines().next().unwrap();

    for wanted in [
        "-- Not in this script: ",
        "trigger t DROP TABLE x",
        "rule r",
        "policy p",
        "statistics st",
        "row security, forced row security",
        "the replica identity",
        "permissions",
        "storage EXTERNAL of column a",
        "n_distinct=5 of column a",
        "statistics target 50 of column b",
        "statistics target 0 of column c",
        "the statistics target of index busy_i",
        "type integer of the sequence of column e",
        "publication jbdb_scratch_pub",
        "the disabled state of constraint checks",
        "owner pg_monitor",
        "the CLUSTER mark of index busy_pkey",
    ] {
        assert!(first.contains(wanted), "{wanted:?} is not in {first}");
    }

    assert_eq!(first.contains("attcompression = p of column b"), compresses, "{first}");
    assert!(busy.lines().nth(1).unwrap().starts_with("CREATE SEQUENCE"), "{busy}");
    refused(&mut client, schema, &table("of_type"), "made from a type").await;
    refused(&mut client, schema, &table("nothing"), "no longer exists").await;
    run(&mut client, "DROP PUBLICATION jbdb_scratch_pub").await;
    run(&mut client, "DROP SCHEMA \"s \"\"é\" CASCADE").await;
}
