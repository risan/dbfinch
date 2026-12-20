//! Compact result storage: each cell is turned into display text once, when it
//! arrives, and kept per column in one string buffer.

pub const CELL_CUT_BYTES: usize = 4 * 1024;
pub const CUT_MARK: &str = "…(cut)";
pub const BYTE_BUDGET: usize = 40 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColKind {
    Number,
    Text,
    Bool,
    DateTime,
    Binary,
    Json,
    Other,
}

impl ColKind {
    pub fn right_aligned(self) -> bool {
        matches!(self, ColKind::Number)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnMeta {
    pub name: String,
    pub type_name: String,
    pub kind: ColKind,
}

#[derive(Clone, Debug, Default)]
struct ColumnCells {
    text: String,
    ends: Vec<u32>,
    nulls: Vec<bool>,
}

impl ColumnCells {
    fn push(&mut self, value: Option<&str>) {
        if let Some(value) = value {
            self.text.push_str(value);
        }

        self.ends.push(self.text.len() as u32);
        self.nulls.push(value.is_none());
    }

    fn get(&self, row: usize) -> Option<&str> {
        if *self.nulls.get(row)? {
            return None;
        }

        let start = if row == 0 { 0 } else { self.ends[row - 1] as usize };
        let end = self.ends[row] as usize;
        Some(&self.text[start..end])
    }

    fn bytes(&self) -> usize {
        self.text.capacity() + self.ends.capacity() * 4 + self.nulls.capacity()
    }

    fn append(&mut self, other: ColumnCells) {
        let base = self.text.len() as u32;
        self.text.push_str(&other.text);
        self.ends.extend(other.ends.iter().map(|end| end + base));
        self.nulls.extend(other.nulls);
    }

    fn shrink(&mut self) {
        self.text.shrink_to_fit();
        self.ends.shrink_to_fit();
        self.nulls.shrink_to_fit();
    }
}

/// Why reading stopped before the end of the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capped {
    RowCap(usize),
    ByteBudget,
}

#[derive(Clone, Debug, Default)]
pub struct ResultTable {
    pub columns: Vec<ColumnMeta>,
    cells: Vec<ColumnCells>,
    rows: usize,
    text_bytes: usize,
}

impl ResultTable {
    pub fn new(columns: Vec<ColumnMeta>) -> Self {
        let cells = columns.iter().map(|_| ColumnCells::default()).collect();
        Self {
            columns,
            cells,
            rows: 0,
            text_bytes: 0,
        }
    }

    /// Same columns, no rows: used for streaming batches.
    pub fn empty_like(&self) -> Self {
        Self::new(self.columns.clone())
    }

    pub fn row_count(&self) -> usize {
        self.rows
    }

    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    /// Adds one row. `values` must have one entry per column.
    pub fn push_row<'a, I>(&mut self, values: I)
    where
        I: IntoIterator<Item = Option<&'a str>>,
    {
        self.push_cells(values);
    }

    /// Like `push_row`, for owned or borrowed text.
    pub fn push_cells<I, S>(&mut self, values: I)
    where
        I: IntoIterator<Item = Option<S>>,
        S: AsRef<str>,
    {
        for (column, value) in self.cells.iter_mut().zip(values) {
            let value = value.as_ref().map(AsRef::as_ref);

            if let Some(value) = value {
                self.text_bytes += value.len();
            }

            column.push(value);
        }

        self.rows += 1;
    }

    pub fn get(&self, row: usize, col: usize) -> Option<&str> {
        self.cells.get(col)?.get(row)
    }

    pub fn is_null(&self, row: usize, col: usize) -> bool {
        self.cells
            .get(col)
            .and_then(|c| c.nulls.get(row).copied())
            .unwrap_or(true)
    }

    /// Approximate heap bytes held by the cell data.
    pub fn bytes(&self) -> usize {
        self.cells.iter().map(ColumnCells::bytes).sum()
    }

    /// Bytes of text pushed so far (cheap; used for the budget while reading).
    pub fn text_bytes(&self) -> usize {
        self.text_bytes + self.rows * self.columns.len() * 5
    }

    /// Appends rows from a batch with the same columns.
    pub fn append(&mut self, other: ResultTable) {
        if self.columns.is_empty() && self.rows == 0 {
            *self = other;
            return;
        }

        self.rows += other.rows;
        self.text_bytes += other.text_bytes;

        for (mine, theirs) in self.cells.iter_mut().zip(other.cells) {
            mine.append(theirs);
        }
    }

    /// Drops the rows but keeps the columns.
    pub fn clear_rows(&mut self) {
        let columns = std::mem::take(&mut self.columns);
        *self = Self::new(columns);
    }

    pub fn shrink(&mut self) {
        for column in &mut self.cells {
            column.shrink();
        }
    }
}

/// Cuts text longer than 4 KB and marks it.
pub fn cut_long(text: &str) -> std::borrow::Cow<'_, str> {
    if text.len() <= CELL_CUT_BYTES {
        return std::borrow::Cow::Borrowed(text);
    }

    let mut end = CELL_CUT_BYTES;

    while !text.is_char_boundary(end) {
        end -= 1;
    }

    std::borrow::Cow::Owned(format!("{}{}", &text[..end], CUT_MARK))
}

pub fn is_cut(text: &str) -> bool {
    text.len() > CELL_CUT_BYTES && text.ends_with(CUT_MARK)
}

/// `0x` plus the first 32 bytes in hex.
pub fn binary_preview(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let shown = bytes.len().min(32);
    let mut out = String::with_capacity(2 + shown * 2 + 16);
    out.push_str("0x");

    for byte in &bytes[..shown] {
        let _ = write!(out, "{byte:02X}");
    }

    if bytes.len() > shown {
        let _ = write!(out, "… ({} bytes)", bytes.len());
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(name: &str) -> ColumnMeta {
        ColumnMeta {
            name: name.into(),
            type_name: "text".into(),
            kind: ColKind::Text,
        }
    }

    #[test]
    fn stores_nulls_and_empty_strings_apart() {
        let mut table = ResultTable::new(vec![meta("a"), meta("b")]);
        table.push_row([None, Some("")]);
        table.push_row([Some("NULL"), Some("x")]);
        assert_eq!(table.get(0, 0), None);
        assert!(table.is_null(0, 0));
        assert_eq!(table.get(0, 1), Some(""));
        assert!(!table.is_null(0, 1));
        assert_eq!(table.get(1, 0), Some("NULL"));
        assert_eq!(table.get(1, 1), Some("x"));
    }

    #[test]
    fn appends_batches() {
        let mut table = ResultTable::new(vec![meta("a")]);
        table.push_row([Some("1")]);
        let mut batch = table.empty_like();
        batch.push_row([Some("22")]);
        batch.push_row([None]);
        table.append(batch);
        assert_eq!(table.row_count(), 3);
        assert_eq!(table.get(1, 0), Some("22"));
        assert_eq!(table.get(2, 0), None);
    }

    #[test]
    fn cuts_long_text_on_char_boundary() {
        let long = "é".repeat(3000);
        let cut = cut_long(&long);
        assert!(cut.ends_with(CUT_MARK));
        assert!(cut.len() <= CELL_CUT_BYTES + CUT_MARK.len());
        assert!(is_cut(&cut));
        assert_eq!(cut_long("short"), "short");
        assert!(!is_cut("short"));
    }

    #[test]
    fn previews_binary() {
        assert_eq!(binary_preview(&[0xde, 0xad]), "0xDEAD");
        let long = vec![0u8; 40];
        let preview = binary_preview(&long);
        assert!(preview.starts_with(&format!("0x{}", "00".repeat(32))));
        assert!(preview.ends_with("(40 bytes)"));
    }

    #[test]
    fn unicode_survives() {
        let mut table = ResultTable::new(vec![meta("a")]);
        table.push_row([Some("日本語 🚀")]);
        assert_eq!(table.get(0, 0), Some("日本語 🚀"));
    }
}
