//! Reads the answers in which the servers say how they would run a statement.
//! Nothing here fails: an answer that cannot be read keeps its text, with a
//! reason.

use serde::Deserialize;
use serde_json::Value;

/// The estimated plans of one request.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub statements: Vec<StatementPlan>,
    /// Why there are no steps to show, although the server answered.
    pub problem: Option<String>,
    /// The answer of the server.
    pub raw: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatementPlan {
    /// The statement, when the server repeats it.
    pub text: String,
    /// The function or procedure that the statement is in.
    pub inside: Option<String>,
    /// In the order of the tree: a step comes before the steps it reads from.
    pub steps: Vec<Step>,
    pub notes: Vec<Note>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Step {
    /// How many steps it is below the first one.
    pub depth: usize,
    pub name: String,
    /// The table and index, or what else it reads from.
    pub object: String,
    /// Estimated rows each time the step runs.
    pub rows: Option<f64>,
    /// As the server gives it, with the steps below.
    pub cost: Option<f64>,
    /// The step's own part of the statement's cost, from 0 to 1. Only SQL
    /// Server has costs that add up.
    pub share: Option<f64>,
    pub details: Vec<(String, String)>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Note {
    pub warning: bool,
    pub text: String,
    /// A statement that the server suggests.
    pub sql: Option<String>,
}

/// Longer answers are only kept as text.
const MAX_BYTES: usize = 16 * 1024 * 1024;
/// Deeper trees are only kept as text.
const MAX_DEPTH: usize = 200;
/// Every step is an array and an object in JSON.
const MAX_JSON_DEPTH: usize = 2 * MAX_DEPTH + 20;

const TOO_LARGE: &str = "The plan is too large to show as steps. Its text can still be copied.";
const TOO_DEEP: &str = "The plan has too many levels to show as steps. Its text can still be copied.";

impl Plan {
    fn new(raw: &str, read: impl FnOnce(&str) -> Result<Vec<StatementPlan>, String>) -> Self {
        let statements = if raw.len() > MAX_BYTES {
            Err(TOO_LARGE.to_owned())
        } else {
            read(raw)
        };
        let too_deep = |statements: &Vec<StatementPlan>| {
            let mut steps = statements.iter().flat_map(|statement| &statement.steps);
            steps.any(|step| step.depth >= MAX_DEPTH)
        };
        let last = |label: &str| {
            NUMBERS.iter().any(|(_, number)| *number == label)
                || matches!(
                    label,
                    "Parallel Aware" | "Scan Direction" | "Startup Cost" | "Plan Width"
                )
        };
        let (mut statements, problem) = match statements {
            Ok(statements) if too_deep(&statements) => (Vec::new(), Some(TOO_DEEP.to_owned())),
            Ok(statements) => (statements, None),
            Err(problem) => (Vec::new(), Some(problem)),
        };

        for step in statements.iter_mut().flat_map(|statement| &mut statement.steps) {
            // Conditions come before numbers.
            step.details.sort_by_key(|(label, _)| last(label));
        }

        Self {
            statements,
            problem,
            raw: raw.to_owned(),
        }
    }
}

fn unreadable(error: impl std::fmt::Display) -> String {
    format!("DBFinch cannot show this plan as steps ({error}). Its text can still be copied.")
}

fn number(text: &str) -> Option<f64> {
    text.trim().parse().ok().filter(|number: &f64| number.is_finite())
}

/// `Showplan` XML of SQL Server.
pub fn sql_server(xml: &str) -> Plan {
    Plan::new(xml, |xml| {
        let document = roxmltree::Document::parse(xml).map_err(unreadable)?;
        let mut statements = Showplan::default().read(document.root_element());

        for statement in &mut statements {
            share_costs(&mut statement.steps);
        }

        Ok(statements)
    })
}

type Xml<'a, 'input> = roxmltree::Node<'a, 'input>;

/// Where an element is in the plan.
#[derive(Clone, Copy, Default)]
struct Place<'a> {
    statement: Option<usize>,
    /// The step around it, and its depth.
    step: Option<(usize, usize)>,
    inside: Option<&'a str>,
}

#[derive(Default)]
struct Showplan {
    statements: Vec<StatementPlan>,
}

impl Showplan {
    /// Walks without recursion: expressions can be nested very deeply.
    fn read(mut self, root: Xml) -> Vec<StatementPlan> {
        let mut left = vec![(root, Place::default())];

        while let Some((node, place)) = left.pop() {
            let place = self.element(node, place);
            let first = left.len();
            left.extend(node.children().filter(Xml::is_element).map(|child| (child, place)));
            left[first..].reverse();
        }

        self.statements
    }

    fn element<'a>(&mut self, node: Xml<'a, '_>, mut place: Place<'a>) -> Place<'a> {
        let tag = node.tag_name().name();

        if let Some(text) = node.attribute("StatementText").filter(|_| tag.starts_with("Stmt")) {
            self.statements.push(StatementPlan {
                // Behind a function or an ELSE, it starts with the `;` before it.
                text: text
                    .trim_matches(|c: char| c.is_whitespace())
                    .trim_start_matches(';')
                    .trim_start()
                    .to_owned(),
                inside: place.inside.map(names),
                ..Default::default()
            });
            place.statement = Some(self.statements.len() - 1);
            place.step = None;
            return place;
        }

        if matches!(tag, "UDF" | "StoredProc") {
            place.inside = node.attribute("ProcName");
            return place;
        }

        let Some(statement) = place.statement.map(|index| &mut self.statements[index]) else {
            return place;
        };

        if tag == "RelOp" {
            let depth = place.step.map_or(0, |(_, depth)| depth + 1);
            statement.steps.push(rel_op(node, depth));
            place.step = Some((statement.steps.len() - 1, depth));
            return place;
        }

        if tag == "MissingIndexGroup" {
            statement.notes.extend(missing_index(node));
        }

        if node
            .parent_element()
            .is_some_and(|parent| parent.has_tag_name_of("Warnings"))
            || (tag == "Warnings" && node.attributes().len() > 0)
        {
            let text = warning(node);

            match place.step {
                Some((step, _)) => statement.steps[step].warnings.push(text),
                None => statement.notes.push(Note {
                    warning: true,
                    text,
                    sql: None,
                }),
            }
        } else if let Some((step, _)) = place.step {
            detail(&mut statement.steps[step], tag, node);
        }

        place
    }
}

trait HasTagName {
    fn has_tag_name_of(&self, name: &str) -> bool;
}

impl HasTagName for Xml<'_, '_> {
    /// Whatever the namespace is.
    fn has_tag_name_of(&self, name: &str) -> bool {
        self.tag_name().name() == name
    }
}

fn is_on(node: Xml, attribute: &str) -> bool {
    matches!(node.attribute(attribute), Some("1" | "true"))
}

/// The numbers of a step, which come after its conditions.
const NUMBERS: [(&str, &str); 6] = [
    ("EstimatedRowsRead", "Rows read"),
    ("EstimateRowsWithoutRowGoal", "Rows without a row goal"),
    ("TableCardinality", "Rows in the table"),
    ("AvgRowSize", "Bytes per row"),
    ("EstimateIO", "I/O cost"),
    ("EstimateCPU", "CPU cost"),
];

fn rel_op(node: Xml, depth: usize) -> Step {
    let value = |name| node.attribute(name).and_then(number);
    let physical = node.attribute("PhysicalOp").unwrap_or("Step");
    let logical = node.attribute("LogicalOp").unwrap_or(physical);
    let lookup = node.children().any(|child| is_on(child, "Lookup"));
    let columnstore = node
        .children()
        .any(|child| child.attribute("Storage") == Some("ColumnStore"));
    let mut details = Vec::new();

    // A lookup in a table without a clustered index says "RID Lookup" itself.
    let name = if lookup && physical == "Clustered Index Seek" {
        "Key Lookup".to_owned()
    } else if physical.ends_with("Index Scan") && columnstore {
        "Columnstore Index Scan".to_owned()
    } else if logical == physical {
        physical.to_owned()
    } else {
        format!("{physical} ({logical})")
    };

    let runs = 1.0 + value("EstimateRebinds").unwrap_or(0.0) + value("EstimateRewinds").unwrap_or(0.0);

    if runs > 1.0 {
        details.push(("Runs".to_owned(), short(runs)));
    }

    for (attribute, label) in NUMBERS {
        if let Some(text) = node.attribute(attribute) {
            details.push((label.to_owned(), text.to_owned()));
        }
    }

    if node.attribute("EstimatedExecutionMode") == Some("Batch") {
        details.push(("Mode".into(), "Batch".into()));
    }

    for (attribute, label) in [("Parallel", "Parallel"), ("Partitioned", "Partitioned")] {
        if is_on(node, attribute) {
            details.push((label.to_owned(), "Yes".to_owned()));
        }
    }

    Step {
        depth,
        name,
        rows: value("EstimateRows"),
        cost: value("EstimatedTotalSubtreeCost"),
        details,
        ..Default::default()
    }
}

/// At most two digits after the point, and none that say nothing.
fn short(number: f64) -> String {
    let text = format!("{number:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// `[a]]b]` is `a]b`.
fn unquoted(name: &str) -> String {
    let name = match name.strip_prefix('[').and_then(|name| name.strip_suffix(']')) {
        Some(name) => name.replace("]]", "]"),
        None => name.to_owned(),
    };

    // SQL Server fills the name of a temporary table up to 128 characters.
    match name.split_once("________") {
        Some((short, _)) if name.starts_with('#') => short.trim_end_matches('_').to_owned(),
        _ => name,
    }
}

/// `[a].[b.c]` without the brackets.
fn names(quoted: &str) -> String {
    quoted.trim_start_matches('[').trim_end_matches(']').replace("].[", ".")
}

fn name_of(node: Xml, attributes: &[&str]) -> String {
    let parts: Vec<String> = attributes
        .iter()
        .filter_map(|name| node.attribute(*name))
        .map(unquoted)
        .filter(|name| !name.is_empty())
        .collect();
    parts.join(".")
}

/// A table with its other name in the query, and an index.
fn object(table: &str, alias: Option<&str>, index: Option<&str>) -> String {
    let mut text = table.to_owned();
    let last = table.rsplit('.').next();

    if let Some(alias) = alias.filter(|alias| last != Some(alias)) {
        text.push(' ');
        text.push_str(alias);
    }

    if let Some(index) = index {
        text.push_str(&format!(" ({index})"));
    }

    text
}

fn columns(node: Xml) -> String {
    let names: Vec<String> = node
        .descendants()
        .filter(|node| node.has_tag_name_of("ColumnReference"))
        .map(|column| {
            let table = if column.attribute("Alias").is_some() {
                "Alias"
            } else {
                "Table"
            };
            let descending = column
                .parent_element()
                .is_some_and(|parent| matches!(parent.attribute("Ascending"), Some("0" | "false")));
            name_of(column, &[table, "Column"]) + if descending { " DESC" } else { "" }
        })
        .collect();
    names.join(", ")
}

fn expression<'a>(node: Xml<'a, '_>) -> Option<&'a str> {
    node.children().find_map(|child| child.attribute("ScalarString"))
}

fn detail(step: &mut Step, tag: &str, node: Xml) {
    let mut add = |label: &str, text: String| {
        let text = text.trim();

        if !text.is_empty() {
            step.details.push((label.to_owned(), text.to_owned()));
        }
    };

    match tag {
        "Object" => {
            let index = node.attribute("Index").map(unquoted);
            let alias = node.attribute("Alias").map(unquoted);
            let text = object(&name_of(node, &["Schema", "Table"]), alias.as_deref(), index.as_deref());
            add(
                "Object",
                name_of(node, &["Server", "Database", "Schema", "Table", "Index"]),
            );

            if step.object.is_empty() {
                step.object = text;
            }
        }
        "Prefix" | "StartRange" | "EndRange" => add("Seek", seek(node)),
        "Predicate" => add("Condition", expression(node).unwrap_or_default().to_owned()),
        "ProbeResidual" | "BuildResidual" | "Residual" => {
            add("Also checks", expression(node).unwrap_or_default().to_owned());
        }
        "SetPredicate" => add("Sets", expression(node).unwrap_or_default().to_owned()),
        "TopExpression" => add("Rows to return", expression(node).unwrap_or_default().to_owned()),
        "TopSort" => add("Rows to return", node.attribute("Rows").unwrap_or_default().to_owned()),
        "DefinedValue" => {
            if let Some(value) = expression(node) {
                let name = node
                    .children()
                    .find(|child| child.has_tag_name_of("ColumnReference"))
                    .map(columns)
                    .unwrap_or_default();
                add(
                    "Computes",
                    if name.is_empty() {
                        value.to_owned()
                    } else {
                        format!("{name} = {value}")
                    },
                );
            }
        }
        "Parallelism" => add(
            "Partitioning",
            node.attribute("PartitioningType").unwrap_or_default().to_owned(),
        ),
        "RemoteQuery" => {
            add("Server", node.attribute("RemoteSource").unwrap_or_default().to_owned());
            add(
                "Remote query",
                node.attribute("RemoteQuery").unwrap_or_default().to_owned(),
            );
        }
        "OutputList" => add("Returns", columns(node)),
        "OrderBy" => add("Order", columns(node)),
        "GroupBy" => add("Groups by", columns(node)),
        "HashKeysBuild" => add("Hash keys of the first input", columns(node)),
        "HashKeysProbe" => add("Hash keys of the second input", columns(node)),
        "OuterReferences" => add("Values from the first input", columns(node)),
        "InnerSideJoinColumns" => add("Join columns of the second input", columns(node)),
        "OuterSideJoinColumns" => add("Join columns of the first input", columns(node)),
        "PartitionColumns" => add("Partitions by", columns(node)),
        _ => {}
    }
}

/// One end of an index range, such as `id >= 5`.
fn seek(node: Xml) -> String {
    let part = |tag: &str| node.children().find(|child| child.has_tag_name_of(tag));
    let operator = match node.attribute("ScanType") {
        Some("EQ") | None => "=",
        Some("GE") => ">=",
        Some("GT") => ">",
        Some("LE") => "<=",
        Some("LT") => "<",
        Some("NE") => "<>",
        Some(other) => other,
    };
    let values: Vec<&str> = part("RangeExpressions")
        .into_iter()
        .flat_map(|values| values.children())
        .filter_map(|value| value.attribute("ScalarString"))
        .collect();
    let columns = part("RangeColumns").map(columns).unwrap_or_default();
    format!("{columns} {operator} {}", values.join(", "))
}

/// `PlanAffectingConvert` becomes "Plan affecting convert: …".
fn warning(node: Xml) -> String {
    let words = |name: &str| {
        let mut text = String::new();

        for (index, letter) in name.char_indices() {
            if index > 0 && letter.is_uppercase() {
                text.push(' ');
            }

            text.push(if index > 0 { letter.to_ascii_lowercase() } else { letter });
        }

        text
    };
    let tag = node.tag_name().name();
    let mut text = match tag {
        "Warnings" => String::new(),
        "PlanAffectingConvert" => "A conversion of types affects the plan".to_owned(),
        "ColumnsWithNoStatistics" => "Columns without statistics".to_owned(),
        _ => words(tag),
    };
    let values = node
        .attributes()
        .filter(|attribute| !matches!(attribute.value(), "0" | "false"))
        .map(|attribute| match attribute.value() {
            "1" | "true" if attribute.name() == "NoJoinPredicate" => {
                "The join has no condition, so every row meets every other row".to_owned()
            }
            "1" | "true" => words(attribute.name()),
            value => format!("{}: {value}", words(attribute.name())),
        });
    let values: Vec<String> = values
        .chain(Some(columns(node)).filter(|text| tag != "Warnings" && !text.is_empty()))
        .collect();

    if !text.is_empty() && !values.is_empty() {
        text.push_str(". ");
    }

    text + &values.join(". ")
}

fn missing_index(group: Xml) -> Option<Note> {
    let index = group.children().find(|child| child.has_tag_name_of("MissingIndex"))?;
    let columns = |usages: &[&str]| -> Vec<String> {
        index
            .children()
            .filter(|group| group.attribute("Usage").is_some_and(|usage| usages.contains(&usage)))
            .flat_map(|group| group.children())
            .filter_map(|column| column.attribute("Name"))
            .map(str::to_owned)
            .collect()
    };
    let mut keys = columns(&["EQUALITY"]);
    keys.extend(columns(&["INEQUALITY"]));
    let included = columns(&["INCLUDE"]);
    let table = ["Database", "Schema", "Table"].map(|part| index.attribute(part).unwrap_or_default());

    let mut name = format!("IX_{}", unquoted(table[2]));
    keys.iter()
        .for_each(|key| name.push_str(&format!("_{}", unquoted(key))));
    // The longest name that SQL Server takes.
    let name: String = name.chars().take(128).collect();

    let mut sql = format!(
        "CREATE INDEX [{}] ON {} ({})",
        name.replace(']', "]]"),
        table.join("."),
        keys.join(", ")
    );

    if !included.is_empty() {
        sql.push_str(&format!(" INCLUDE ({})", included.join(", ")));
    }

    let impact = group.attribute("Impact").and_then(number).map(short);
    Some(Note {
        warning: false,
        text: match impact {
            Some(impact) => format!("The server estimates that this index would lower the cost by {impact}%:"),
            None => "The server suggests this index:".to_owned(),
        },
        sql: Some(sql + ";"),
    })
}

/// SQL Server counts a step with all steps below it.
fn share_costs(steps: &mut [Step]) {
    let total: f64 = steps
        .iter()
        .filter(|step| step.depth == 0)
        .filter_map(|step| step.cost)
        .sum();

    if total <= 0.0 {
        return;
    }

    // The steps around the current one, by depth.
    let mut around: Vec<usize> = Vec::new();
    let mut own: Vec<Option<f64>> = steps.iter().map(|step| step.cost).collect();

    for (index, step) in steps.iter().enumerate() {
        around.truncate(step.depth);

        if let (Some(&parent), Some(cost)) = (around.last(), step.cost)
            && let Some(parent) = own[parent].as_mut()
        {
            *parent -= cost;
        }

        around.push(index);
    }

    for (step, own) in steps.iter_mut().zip(own) {
        step.share = own.map(|own| (own / total).clamp(0.0, 1.0));
    }
}

/// How deeply the arrays and objects are nested.
fn json_depth(json: &str) -> usize {
    let (mut depth, mut deepest) = (0_usize, 0);
    let mut bytes = json.bytes();
    let mut in_text = false;

    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' if in_text => {
                bytes.next();
            }
            b'"' => in_text = !in_text,
            b'[' | b'{' if !in_text => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' if !in_text => depth = depth.saturating_sub(1),
            _ => {}
        }
    }

    deepest
}

fn read_json(json: &str) -> Result<Value, String> {
    if json_depth(json) > MAX_JSON_DEPTH {
        return Err(TOO_DEEP.to_owned());
    }

    // The reader's own limit is about 60 steps.
    let mut reader = serde_json::Deserializer::from_str(json);
    reader.disable_recursion_limit();
    let value = Value::deserialize(&mut reader).map_err(unreadable)?;
    reader.end().map_err(unreadable)?;
    Ok(value)
}

fn json_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "Yes".into(),
        Value::Bool(false) => "No".into(),
        Value::Array(items) => items.iter().map(json_text).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

/// `EXPLAIN (FORMAT JSON)` of PostgreSQL.
pub fn postgres(json: &str) -> Plan {
    Plan::new(json, |json| {
        let Value::Array(answers) = read_json(json)? else {
            return Err(unreadable("no list of plans"));
        };
        Ok(answers.iter().map(postgres_statement).collect())
    })
}

fn postgres_statement(answer: &Value) -> StatementPlan {
    let mut statement = StatementPlan::default();
    let Value::Object(answer) = answer else {
        // A rule can turn the statement into one without a plan.
        statement.notes.push(Note {
            text: json_text(answer),
            ..Default::default()
        });
        return statement;
    };

    let mut left: Vec<(&Value, usize)> = answer.get("Plan").map(|plan| (plan, 0)).into_iter().collect();

    while let Some((node, depth)) = left.pop() {
        statement.steps.push(postgres_step(node, depth));
        let below = node.get("Plans").and_then(Value::as_array);
        left.extend(below.into_iter().flatten().rev().map(|child| (child, depth + 1)));
    }

    for (key, value) in answer.iter().filter(|(key, _)| *key != "Plan") {
        statement.notes.push(Note {
            text: format!("{key}: {}", json_text(value)),
            ..Default::default()
        });
    }

    statement
}

fn postgres_step(node: &Value, depth: usize) -> Step {
    let text = |key: &str| node.get(key).and_then(Value::as_str);
    let is = |key: &str| node.get(key) == Some(&Value::Bool(true));
    let kind = text("Node Type").unwrap_or("Step");
    // The names of the text format, which people know best.
    let mut name = match (kind, text("Strategy"), text("Join Type")) {
        ("ModifyTable", ..) => text("Operation").unwrap_or(kind).to_owned(),
        ("Aggregate", Some("Hashed"), _) => "HashAggregate".into(),
        ("Aggregate", Some("Sorted"), _) => "GroupAggregate".into(),
        ("Aggregate", Some("Mixed"), _) => "MixedAggregate".into(),
        ("Nested Loop", _, Some(join)) if join != "Inner" => format!("Nested Loop {join} Join"),
        (_, _, Some(join)) if join != "Inner" && kind.ends_with(" Join") => {
            format!("{} {join} Join", kind.trim_end_matches(" Join"))
        }
        _ => kind.to_owned(),
    };

    if let Some(partial) = text("Partial Mode").filter(|mode| *mode != "Simple") {
        name = format!("{partial} {name}");
    }

    if is("Parallel Aware") {
        name = format!("Parallel {name}");
    }

    if text("Scan Direction") == Some("Backward") {
        name.push_str(" Backward");
    }

    if let Some(plan) = text("Subplan Name") {
        name.push_str(&format!(" ({plan})"));
    }

    let table = [
        "Relation Name",
        "CTE Name",
        "Function Name",
        "Table Function Name",
        "Tuplestore Name",
    ]
    .iter()
    .find_map(|key| text(key));
    let table = match (text("Schema").filter(|_| text("Relation Name").is_some()), table) {
        (Some(schema), Some(table)) => format!("{schema}.{table}"),
        (_, table) => table.unwrap_or_default().to_owned(),
    };
    let index = text("Index Name");
    let object = match (table.is_empty(), index) {
        (true, index) => index.or(text("Alias")).unwrap_or_default().to_owned(),
        (false, index) => object(&table, text("Alias"), index),
    };

    const SHOWN: &[&str] = &[
        "Node Type",
        "Plans",
        "Parent Relationship",
        "Subplan Name",
        "Partial Mode",
        "Relation Name",
        "Schema",
        "Alias",
        "Index Name",
        "Plan Rows",
        "Total Cost",
    ];
    let details = node
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, value)| !SHOWN.contains(&key.as_str()) && **value != Value::Bool(false))
        .map(|(key, value)| (key.clone(), json_text(value)))
        .collect();

    Step {
        depth,
        name,
        object,
        rows: node.get("Plan Rows").and_then(Value::as_f64),
        cost: node.get("Total Cost").and_then(Value::as_f64),
        details,
        ..Default::default()
    }
}

/// What `FORMAT=TREE` says of a statement that only the older executor can run.
pub fn mysql_has_no_tree(answer: &str) -> bool {
    answer.contains("<not executable by iterator executor>")
}

/// `EXPLAIN FORMAT=TREE` of MySQL.
pub fn mysql_tree(tree: &str) -> Plan {
    Plan::new(tree, |tree| {
        let mut lines: Vec<(usize, String)> = Vec::new();

        for line in tree.lines() {
            let start = line.trim_start_matches(' ');

            if let Some(text) = start.strip_prefix("-> ") {
                lines.push(((line.len() - start.len()) / 4, text.to_owned()));
            } else if let Some((_, text)) = lines.last_mut() {
                // A line break inside a condition.
                text.push('\n');
                text.push_str(line);
            }
        }

        if lines.is_empty() {
            return Err(unreadable("it has no steps"));
        }

        Ok(vec![StatementPlan {
            steps: lines.iter().map(|(depth, line)| mysql_step(line, *depth)).collect(),
            ..Default::default()
        }])
    })
}

/// `Index lookup on o using k (a=1)  (cost=1.5..2.5 rows=3)`.
fn mysql_step(line: &str, depth: usize) -> Step {
    let line = line.trim_end();
    let mut step = Step {
        depth,
        ..Default::default()
    };
    let numbers = line
        .rfind("  (cost=")
        .or_else(|| line.rfind("  (rows="))
        .filter(|start| line.ends_with(')') && !line[start + 3..].contains('('));
    let what = match numbers {
        Some(start) => {
            for part in line[start + 3..line.len() - 1].split(' ') {
                match part.split_once('=') {
                    // The first number is the cost up to the first row.
                    Some(("cost", cost)) => step.cost = number(cost.rsplit("..").next().unwrap_or(cost)),
                    Some(("rows", rows)) => step.rows = number(rows),
                    _ => {}
                }
            }

            line[..start].trim_end()
        }
        None => line,
    };

    let is_name = |text: &str| text.chars().all(|c| c.is_ascii_alphabetic() || matches!(c, ' ' | '-'));
    let on = what.split_once(" on ").filter(|(name, _)| {
        is_name(name) && (name.ends_with("scan") || name.ends_with("lookup") || name.ends_with("search"))
    });
    let into = ["Insert into ", "Replace into ", "Update ", "Delete from "]
        .iter()
        .find_map(|name| what.strip_prefix(name).map(|rest| (name.trim_end(), rest)));

    if let Some((name, rest)) = on {
        let (table, index) = match rest.split_once(" using ") {
            Some((table, index)) => {
                let end = index
                    .find(" over ")
                    .or_else(|| index.find(" ("))
                    .or_else(|| index.find(", "));
                (table, Some(&index[..end.unwrap_or(index.len())]))
            }
            None => (rest, None),
        };
        step.name = name.to_owned();
        step.object = object(table, None, index);
    } else if let Some((name, rest)) = into {
        step.name = name.to_owned();
        step.object = rest.to_owned();
    } else if let Some((name, _)) = what.split_once(": ").filter(|(name, _)| is_name(name)) {
        step.name = name.to_owned();
    } else {
        step.name = what.to_owned();
    }

    if what != step.name {
        step.details.push(("Step".into(), what.to_owned()));
    }

    step
}

/// `EXPLAIN FORMAT=JSON` of MySQL, for a statement without a tree.
pub fn mysql_json(json: &str) -> Plan {
    Plan::new(json, |json| {
        let answer = read_json(json)?;
        let mut statement = StatementPlan::default();
        mysql_block(&answer, 0, &mut statement);

        if statement.steps.is_empty() && statement.notes.is_empty() {
            return Err("This server has no steps for this statement. Its answer can still be copied.".into());
        }

        Ok(vec![statement])
    })
}

/// `read_json` has limited the depth.
fn mysql_block(value: &Value, depth: usize, statement: &mut StatementPlan) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| mysql_block(item, depth, statement)),
        Value::Object(fields) => {
            if let Some(message) = fields.get("message").and_then(Value::as_str) {
                statement.notes.push(Note {
                    text: message.to_owned(),
                    ..Default::default()
                });
            }

            for (key, below) in fields {
                let name = match key.as_str() {
                    "table" if below.is_object() => {
                        statement.steps.push(mysql_table(below, depth));
                        mysql_block(below, depth + 1, statement);
                        continue;
                    }
                    "cost_info" => continue,
                    "ordering_operation" => "Sort",
                    "grouping_operation" => "Group",
                    "duplicates_removal" => "Remove duplicates",
                    "windowing" => "Window functions",
                    "buffer_result" => "Buffer",
                    "union_result" => "Union",
                    "materialized_from_subquery" => "Materialize",
                    _ => {
                        mysql_block(below, depth, statement);
                        continue;
                    }
                };
                statement.steps.push(Step {
                    depth,
                    name: name.to_owned(),
                    details: plain_fields(below, &[]),
                    ..Default::default()
                });
                mysql_block(below, depth + 1, statement);
            }
        }
        _ => {}
    }
}

/// The fields that hold a value and not another part of the plan.
fn plain_fields(value: &Value, shown: &[&str]) -> Vec<(String, String)> {
    let is_plain = |value: &Value| match value {
        Value::Array(items) => items.iter().all(|item| !item.is_object() && !item.is_array()),
        other => !other.is_object(),
    };
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, value)| !shown.contains(&key.as_str()) && is_plain(value))
        .map(|(key, value)| {
            let mut label = key.replace('_', " ");

            if let Some(first) = label.get_mut(..1) {
                first.make_ascii_uppercase();
            }

            (label, json_text(value))
        })
        .collect()
}

fn mysql_table(table: &Value, depth: usize) -> Step {
    let text = |key: &str| table.get(key).and_then(Value::as_str);
    let read = match text("access_type") {
        Some("ALL") => "Table scan",
        Some("index") => "Index scan",
        Some("range") => "Index range scan",
        Some("ref" | "ref_or_null") => "Index lookup",
        Some("eq_ref") => "Single-row index lookup",
        Some("const" | "system") => "Constant row",
        Some(other) => other,
        None => "Table",
    };
    let writes = [
        ("insert", "Insert"),
        ("replace", "Replace"),
        ("update", "Update"),
        ("delete", "Delete"),
    ];
    let write = writes
        .iter()
        .find(|(key, _)| table.get(key) == Some(&Value::Bool(true)));
    let name = match write {
        Some((_, write)) => format!("{write} ({})", read.to_lowercase()),
        None => read.to_owned(),
    };
    let decimal = |value: &Value| value.as_f64().or_else(|| value.as_str().and_then(number));

    Step {
        depth,
        name,
        object: object(text("table_name").unwrap_or_default(), None, text("key")),
        rows: table.get("rows_examined_per_scan").and_then(decimal),
        cost: table.pointer("/cost_info/prefix_cost").and_then(decimal),
        details: plain_fields(table, &["table_name", "key", "rows_examined_per_scan", "message"]),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers of SQL Server 2022, PostgreSQL 17 and MySQL 8.4 about invented tables.
    macro_rules! saved {
        ($name:literal) => {
            include_str!(concat!("../tests/plans/", $name))
        };
    }

    /// One line for each step: its name, object, rows, cost and share.
    fn outline(plan: &Plan) -> Vec<String> {
        assert_eq!(plan.problem, None);
        let number = |number: Option<f64>| number.map_or("-".to_owned(), short);
        let steps = plan.statements.iter().flat_map(|statement| &statement.steps);
        steps
            .map(|step| {
                let share = step
                    .share
                    .map_or(String::new(), |share| format!(" {:.0}%", share * 100.0));
                let indent = "  ".repeat(step.depth);
                let name = format!("{} [{}]", step.name, step.object);
                format!("{indent}{name} {} {}{share}", number(step.rows), number(step.cost))
            })
            .collect()
    }

    fn details<'a>(step: &'a Step, label: &str) -> Vec<&'a str> {
        let found = step.details.iter().filter(|(name, _)| name == label);
        found.map(|(_, text)| text.as_str()).collect()
    }

    #[test]
    fn reads_a_seek_of_sql_server() {
        let plan = sql_server(saved!("sql_server_seek.xml"));
        assert_eq!(
            outline(&plan),
            ["Clustered Index Seek [dbo.orders (PK_orders)] 1 0 100%"]
        );
        assert_eq!(plan.statements[0].text, "SELECT * FROM dbo.orders WHERE id = 5");
        let step = &plan.statements[0].steps[0];
        assert_eq!(step.cost, Some(0.0032831));
        assert_eq!(details(step, "Object"), ["p5.dbo.orders.PK_orders"]);
        assert_eq!(details(step, "Seek"), ["orders.id = CONVERT_IMPLICIT(int,[@1],0)"]);
        assert_eq!(details(step, "Rows in the table"), ["50000"]);
        assert_eq!(step.details.last().unwrap().0, "CPU cost", "numbers come last");
        assert!(plan.raw.starts_with("<ShowPlanXML"));
    }

    #[test]
    fn reads_joins_of_sql_server() {
        let plan = sql_server(saved!("sql_server_join.xml"));
        assert_eq!(
            outline(&plan),
            [
                "Sort [] 1 1.06 1%",
                "  Stream Aggregate (Aggregate) [] 1 1.04 0%",
                "    Sort [] 19 1.04 1%",
                "      Nested Loops (Inner Join) [] 19 1.03 0%",
                "        Hash Match (Aggregate) [] 19 1.03 8%",
                "          Clustered Index Scan [dbo.orders o (PK_orders)] 936.86 0.94 89%",
                "        Clustered Index Seek [dbo.customers c (PK_customers)] 1 0.01 1%",
            ]
        );
        let steps = &plan.statements[0].steps;
        assert_eq!(details(&steps[0], "Order"), ["Expr1002 DESC"]);
        assert_eq!(details(&steps[1], "Groups by"), ["c.name"]);
        assert_eq!(details(&steps[1], "Computes"), ["Expr1002 = SUM([partialagg1003])"]);
        assert_eq!(details(&steps[6], "Runs"), ["19"]);
        assert_eq!(
            details(&steps[6], "Condition"),
            ["[p5].[dbo].[customers].[id] as [c].[id]<(20)"]
        );
        let shares: f64 = steps.iter().filter_map(|step| step.share).sum();
        assert!((shares - 1.0).abs() < 0.001, "{shares}");

        let parallel = sql_server(saved!("sql_server_parallel.xml"));
        assert_eq!(outline(&parallel).len(), 12);
        let steps = &parallel.statements[0].steps;
        assert_eq!(steps[1].name, "Parallelism (Gather Streams)");
        assert_eq!(details(&steps[4], "Partitions by"), ["c.name"]);
        assert_eq!(details(&steps[4], "Parallel"), ["Yes"]);
    }

    #[test]
    fn reads_writes_and_batches_of_sql_server() {
        let delete = sql_server(saved!("sql_server_delete.xml"));
        assert_eq!(
            outline(&delete),
            [
                "Assert [] 1 0.03 0%",
                "  Nested Loops (Left Semi Join) [] 1 0.03 0%",
                "    Clustered Index Delete (Delete) [dbo.customers (PK_customers)] 1 0.02 88%",
                "    Index Seek [dbo.orders (IX_orders_customer)] 1 0 12%",
            ]
        );
        assert_eq!(
            details(&delete.statements[0].steps[2], "Object"),
            ["p5.dbo.customers.PK_customers", "p5.dbo.customers.IX_code"]
        );

        let several = sql_server(saved!("sql_server_several.xml"));
        let texts: Vec<(&str, usize)> = several
            .statements
            .iter()
            .map(|s| (s.text.as_str(), s.steps.len()))
            .collect();
        assert_eq!(
            texts,
            [
                ("DECLARE @a int = 1;", 0),
                ("SET @a = 2;", 0),
                ("IF EXISTS (SELECT 1 FROM dbo.orders WHERE id = @a)", 4),
                ("SELECT COUNT(*) FROM dbo.orders", 3),
                ("ELSE UPDATE dbo.orders SET note = NULL WHERE id = @a", 1),
            ]
        );
        // Each statement has its own whole.
        assert_eq!(several.statements[4].steps[0].share, Some(1.0));
        assert_eq!(outline(&sql_server(saved!("sql_server_cte.xml"))).len(), 13);
    }

    #[test]
    fn reads_what_sql_server_suggests_and_warns_of() {
        let missing = sql_server(saved!("sql_server_missing.xml"));
        assert_eq!(
            missing.statements[0].notes,
            [Note {
                warning: false,
                text: "The server estimates that this index would lower the cost by 99.6%:".into(),
                sql: Some("CREATE INDEX [IX_orders_total] ON [p5].[dbo].[orders] ([total]);".into()),
            }]
        );
        let join = sql_server(saved!("sql_server_join.xml"));
        assert_eq!(
            join.statements[0].notes[0].sql.as_deref(),
            Some(
                "CREATE INDEX [IX_orders_customer_id_note] ON [p5].[dbo].[orders] ([customer_id], [note]) INCLUDE ([total]);"
            )
        );

        let warning = sql_server(saved!("sql_server_warning.xml"));
        let note = &warning.statements[0].notes[0];
        assert!(note.warning);
        assert!(
            note.text
                .starts_with("A conversion of types affects the plan. Convert issue: Seek Plan")
        );

        // On a step, as SQL Server writes it for a join without a condition.
        let xml = saved!("sql_server_warning.xml").replace(
            "<OutputList>",
            "<Warnings NoJoinPredicate=\"1\"><ColumnsWithNoStatistics><ColumnReference Table=\"[a.b]\" Column=\"c]]d\"/>\
             </ColumnsWithNoStatistics></Warnings><OutputList>",
        );
        let plan = sql_server(&xml);
        assert_eq!(
            plan.statements[0].steps[0].warnings,
            [
                "The join has no condition, so every row meets every other row",
                "Columns without statistics. a.b.c]]d"
            ]
        );
    }

    #[test]
    fn reads_functions_partitions_and_plain_values_of_sql_server() {
        let function = sql_server(saved!("sql_server_udf.xml"));
        let inside: Vec<Option<&str>> = function.statements.iter().map(|s| s.inside.as_deref()).collect();
        assert_eq!(inside, [None, Some("p5.dbo.f"), Some("p5.dbo.f")]);
        assert_eq!(function.statements[1].steps.len(), 3);
        assert_eq!(function.statements[1].steps[0].depth, 0);

        let parts = sql_server(saved!("sql_server_parts.xml"));
        assert_eq!(details(&parts.statements[0].steps[0], "Partitioned"), ["Yes"]);
        assert_eq!(details(&parts.statements[0].steps[0], "Seek").len(), 4);

        let none = sql_server(saved!("sql_server_none.xml"));
        assert_eq!((none.statements.len(), none.problem.clone()), (1, None));
        assert!(none.statements[0].steps.is_empty());
    }

    #[test]
    fn names_of_sql_server_are_readable() {
        assert_eq!(unquoted("[a]]b]"), "a]b");
        assert_eq!(unquoted("plain"), "plain");
        assert_eq!(unquoted(&format!("[#kept{}00000000000A]", "_".repeat(100))), "#kept");
        assert_eq!(unquoted("[a________b]"), "a________b");

        let lookup =
            "<RelOp PhysicalOp='Clustered Index Seek' LogicalOp='Clustered Index Seek'><IndexScan Lookup='1'/></RelOp>";
        let xml = format!("<ShowPlanXML><StmtSimple StatementText='x'>{lookup}</StmtSimple></ShowPlanXML>");
        assert_eq!(sql_server(&xml).statements[0].steps[0].name, "Key Lookup");
        let heap = xml.replace("Clustered Index Seek", "RID Lookup");
        assert_eq!(sql_server(&heap).statements[0].steps[0].name, "RID Lookup");
        let columns = xml
            .replace("Index Seek", "Index Scan")
            .replace("Lookup=", "Storage='ColumnStore' Lookup=");
        assert_eq!(
            sql_server(&columns).statements[0].steps[0].name,
            "Columnstore Index Scan"
        );
    }

    #[test]
    fn reads_plans_of_postgres() {
        assert_eq!(
            outline(&postgres(saved!("postgres_join.json"))),
            [
                "Limit [] 1 5355.42",
                "  Sort [] 1 5355.42",
                "    Finalize GroupAggregate [] 1 5355.41",
                "      Gather Merge [] 2 5355.38",
                "        Sort [] 1 4355.13",
                "          Partial HashAggregate [] 1 4355.11",
                "            Hash Join [] 1583 4347.18",
                "              Parallel Seq Scan [orders o] 83333 4118.67",
                "              Hash [] 19 8.61",
                "                Index Scan [customers c (customers_pkey)] 19 8.61",
            ]
        );
        assert_eq!(
            outline(&postgres(saved!("postgres_cte.json"))),
            [
                "Hash Join [] 3 9.32",
                "  Index Only Scan (CTE x) [customers (customers_pkey)] 8 8.41",
                "  Result (InitPlan 3) [] 1 0.47",
                "    Limit (InitPlan 2) [] 1 0.46",
                "      Index Only Scan [orders (orders_pkey)] 200000 8284.42",
                "  CTE Scan [x b] 8 0.16",
                "  Hash [] 3 0.18",
                "    CTE Scan [x a] 3 0.18",
            ]
        );
        let delete = postgres(saved!("postgres_delete.json"));
        assert_eq!(
            outline(&delete),
            [
                "Delete [customers] 0 8.29",
                "  Index Scan [customers (customers_pkey)] 1 8.29",
            ]
        );
        assert_eq!(details(&delete.statements[0].steps[1], "Index Cond"), ["(id = 5)"]);
        assert_eq!(
            delete.statements[0].steps[1].details[0].0, "Index Cond",
            "it comes first"
        );
        // A step can cost more than the one above it, so there are no shares.
        let limit = postgres(saved!("postgres_limit.json"));
        let costs: Vec<f64> = limit.statements[0].steps.iter().filter_map(|step| step.cost).collect();
        assert!(costs[1] > 100.0 * costs[0], "{costs:?}");
        assert!(limit.statements[0].steps.iter().all(|step| step.share.is_none()));

        assert_eq!(outline(&postgres(saved!("postgres_parts.json"))).len(), 3);
        assert_eq!(outline(&postgres(saved!("postgres_seek.json"))).len(), 1);
        assert_eq!(outline(&postgres(saved!("postgres_none.json"))), ["Result [] 1 0.01"]);
        assert_eq!(outline(&postgres(saved!("postgres_parallel.json"))).len(), 3);
    }

    #[test]
    fn keeps_what_it_does_not_know_of_postgres() {
        let plan = postgres(
            r#"[{"Plan": {"Node Type": "Merge Join", "Join Type": "Left", "Alias": "a", "New Key": ["x", 1, true],
                 "New Off": false, "Deep": {"a": 1}}, "JIT": {"Functions": 3}}, "Utility Statement"]"#,
        );
        let step = &plan.statements[0].steps[0];
        assert_eq!((step.name.as_str(), step.object.as_str()), ("Merge Left Join", "a"));
        assert_eq!(details(step, "New Key"), ["x, 1, Yes"]);
        assert_eq!(details(step, "Deep"), [r#"{"a":1}"#]);
        assert!(details(step, "New Off").is_empty());
        assert_eq!(plan.statements[0].notes[0].text, r#"JIT: {"Functions":3}"#);
        assert_eq!(plan.statements[1].notes[0].text, "Utility Statement");
    }

    #[test]
    fn reads_trees_of_mysql() {
        let join = mysql_tree(saved!("mysql_join.txt"));
        assert_eq!(
            outline(&join),
            [
                "Limit [] - -",
                "  Sort [] - -",
                "    Table scan [<temporary>] - -",
                "      Aggregate using temporary table [] - -",
                "        Nested loop inner join [] 40.5 132",
                "          Filter [] 19 4.06",
                "            Index range scan [c (PRIMARY)] 19 4.06",
                "          Filter [] 2.13 4.81",
                "            Index lookup [o (orders_customer)] 19.2 4.81",
            ]
        );
        assert_eq!(
            details(&join.statements[0].steps[8], "Step"),
            ["Index lookup on o using orders_customer (customer_id=c.id)"]
        );

        let sub = mysql_tree(saved!("mysql_sub.txt"));
        assert_eq!(
            outline(&sub)[5..],
            [
                "Select #2 (subquery in projection; dependent) [] - -",
                "  Aggregate [] 1 4.09",
                "    Covering index lookup [o (orders_customer)] 19.2 2.17",
            ]
        );
        assert_eq!(
            details(&sub.statements[0].steps[1], "Step"),
            ["Filter: ((c.`name` = 'a\\nb -> c') and (c.id is not null))"]
        );

        let cte = mysql_tree(saved!("mysql_cte.txt"));
        assert_eq!(outline(&cte).len(), 10);
        // The cost to the last row, not to the first.
        assert_eq!(cte.statements[0].steps[1].cost, Some(2.84));

        for (plan, first) in [
            (saved!("mysql_insert.txt"), "Insert into [customers] - -"),
            (saved!("mysql_deletejoin.txt"), "Delete from [c (buffered)] 1920 2824"),
            (saved!("mysql_union.txt"), "Table scan [<union temporary>] 2920 2392"),
            (saved!("mysql_none.txt"), "Rows fetched before execution [] 1 0"),
            (saved!("mysql_never.txt"), "Zero rows (Impossible WHERE) [] 0 0"),
        ] {
            assert_eq!(outline(&mysql_tree(plan))[0], first);
        }

        assert!(mysql_has_no_tree(saved!("mysql_delete.txt")));
        assert!(!mysql_has_no_tree(saved!("mysql_join.txt")));
    }

    #[test]
    fn reads_lines_of_mysql_that_look_odd() {
        let plan = mysql_tree(
            "-> Filter: (a = 'x\ny')  (cost=1.92e+6 rows=2)\n    -> Limit: 5 row(s)\n    -> Table scan on t (cost=1",
        );
        let steps = &plan.statements[0].steps;
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].cost, Some(1.92e6));
        assert_eq!(details(&steps[0], "Step"), ["Filter: (a = 'x\ny')"]);
        assert_eq!((steps[1].depth, steps[1].cost), (1, None));
        assert_eq!(steps[2].cost, None);
    }

    #[test]
    fn reads_json_of_mysql() {
        let delete = mysql_json(saved!("mysql_delete.json"));
        assert_eq!(
            outline(&delete),
            ["Delete (index range scan) [customers (PRIMARY)] 1 -"]
        );
        assert_eq!(
            details(&delete.statements[0].steps[0], "Attached condition"),
            ["(`p5`.`customers`.`id` = 5)"]
        );
        assert_eq!(
            outline(&mysql_json(saved!("mysql_update.json"))),
            [
                "Update (table scan) [customers] 1000 101",
                "Single-row index lookup [<subquery2> (<auto_distinct_key>)] 1 -",
                "  Materialize [] - -",
                "    Table scan [orders] 19200 1960.25",
            ]
        );

        let message = mysql_json(r#"{"query_block": {"select_id": 1, "message": "Deleting all rows"}}"#);
        assert_eq!(message.statements[0].notes[0].text, "Deleting all rows");

        // The other format, `explain_json_format_version = 2`.
        let other = mysql_json(r#"{"operation": "<not executable by iterator executor>", "query_type": "delete"}"#);
        assert!(other.problem.unwrap().contains("no steps"));
        assert!(other.raw.contains("iterator"));
    }

    /// Every one keeps its text, and none ends the app.
    #[test]
    fn answers_that_cannot_be_read_keep_their_text() {
        type Read = fn(&str) -> Plan;
        let readers: [(Read, &str); 4] = [
            (sql_server, saved!("sql_server_join.xml")),
            (postgres, saved!("postgres_join.json")),
            (mysql_tree, saved!("mysql_join.txt")),
            (mysql_json, saved!("mysql_update.json")),
        ];

        for (index, (read, good)) in readers.into_iter().enumerate() {
            for text in ["", " ", "null", "{}", "<a", "é", "[[", "\"", "\\"] {
                let plan = read(text);
                assert_eq!(plan.raw, text);
                assert!(
                    plan.problem.is_some() || plan.statements.iter().all(|s| s.steps.is_empty()),
                    "{text}"
                );
            }

            for end in (0..good.len()).step_by(97) {
                let cut = &good[..end];
                let plan = read(cut);
                assert_eq!(plan.raw, cut);
                // Half a tree of MySQL is still a tree.
                assert!(index == 2 || plan.problem.is_some(), "{index}: {end}");
            }

            let large = read(&"x".repeat(MAX_BYTES + 1));
            assert_eq!(large.problem.as_deref(), Some(TOO_LARGE));
            assert_eq!(large.raw.len(), MAX_BYTES + 1);
        }
    }

    /// On a stack smaller than that of any thread of the app.
    #[test]
    fn deep_plans_do_not_overflow_the_stack() {
        let nested = |depth: usize, open: &str, inner: &str, close: &str| {
            format!("{}{inner}{}", open.repeat(depth), close.repeat(depth))
        };
        let work = move || {
            for (depth, fits) in [(MAX_DEPTH, true), (MAX_DEPTH + 1, false), (100_000, false)] {
                let steps = nested(depth, "<RelOp PhysicalOp='a'><B>", "", "</B></RelOp>");
                let xml = format!("<ShowPlanXML><StmtSimple StatementText='x'>{steps}</StmtSimple></ShowPlanXML>");
                let json = nested(
                    depth - 1,
                    r#"{"Node Type": "a", "Plans": ["#,
                    r#"{"Node Type": "b"}"#,
                    "]}",
                );
                let json = format!(r#"[{{"Plan": {json}}}]"#);
                let tree: String = (0..depth.min(2000))
                    .map(|d| format!("{}-> a\n", "    ".repeat(d)))
                    .collect();

                for plan in [sql_server(&xml), postgres(&json), mysql_tree(&tree)] {
                    assert_eq!(plan.problem.is_none(), fits, "{depth}: {:?}", plan.problem);
                    let steps: usize = plan.statements.iter().map(|s| s.steps.len()).sum();
                    assert_eq!(steps, if fits { depth } else { 0 });
                }

                assert!(mysql_json(&nested(depth * 3, "{\"a\": ", "1", "}")).problem.is_some());
            }

            // Expressions nest without steps.
            let deep = nested(100_000, "<ScalarOperator>", "", "</ScalarOperator>");
            let xml =
                format!("<ShowPlanXML><StmtSimple StatementText='x'><RelOp>{deep}</RelOp></StmtSimple></ShowPlanXML>");
            assert_eq!(sql_server(&xml).statements[0].steps.len(), 1);
        };
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(work)
            .unwrap()
            .join()
            .unwrap();
    }
}
