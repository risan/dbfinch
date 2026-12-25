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
    // The high bit marks NULL. Each column stays within the run's byte budget.
    ends: Vec<u32>,
}

const NULL_FLAG: u32 = 1 << 31;
const END_MASK: u32 = NULL_FLAG - 1;

fn end_offset(bytes: usize) -> u32 {
    assert!(
        bytes <= END_MASK as usize,
        "result column text exceeds the offset limit"
    );
    bytes as u32
}

impl ColumnCells {
    fn push(&mut self, value: Option<&str>) {
        let text = value.unwrap_or_default();
        let end = end_offset(self.text.len() + text.len());
        self.text.push_str(text);
        self.ends.push(if value.is_none() { end | NULL_FLAG } else { end });
    }

    fn get(&self, row: usize) -> Option<&str> {
        let end = *self.ends.get(row)?;
        if end & NULL_FLAG != 0 {
            return None;
        }

        let start = if row == 0 { 0 } else { self.ends[row - 1] & END_MASK };
        Some(&self.text[start as usize..end as usize])
    }

    fn is_null(&self, row: usize) -> bool {
        self.ends.get(row).is_none_or(|end| end & NULL_FLAG != 0)
    }

    fn bytes(&self) -> usize {
        self.text.capacity() + self.ends.capacity() * std::mem::size_of::<u32>()
    }

    fn append(&mut self, other: ColumnCells) {
        if self.ends.is_empty() {
            *self = other;
            // The UI budgets allocated capacity after each batch. Release any
            // growth slack from collecting this first batch before that check.
            self.shrink();
            return;
        }

        end_offset(self.text.len() + other.text.len());
        let base = self.text.len() as u32;
        self.text.push_str(&other.text);
        self.ends.extend(
            other
                .ends
                .into_iter()
                .map(|end| ((end & END_MASK) + base) | (end & NULL_FLAG)),
        );
    }

    fn shrink(&mut self) {
        self.text.shrink_to_fit();
        self.ends.shrink_to_fit();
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
        self.cells.get(col).is_none_or(|column| column.is_null(row))
    }

    /// How many cells hold only the start of their value.
    pub fn shortened_cells(&self) -> usize {
        (0..self.column_count())
            .map(|col| {
                (0..self.rows)
                    .filter(|row| self.get(*row, col).is_some_and(is_shortened))
                    .count()
            })
            .sum()
    }

    /// Approximate heap bytes held by the cell data.
    pub fn bytes(&self) -> usize {
        self.cells.iter().map(ColumnCells::bytes).sum()
    }

    /// Bytes charged while reading. Keep the per-cell charge stable across storage changes.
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

/// The cell holds only the start of its value: long text, or a preview of
/// long binary data.
pub fn is_shortened(text: &str) -> bool {
    is_cut(text) || is_long_preview(text)
}

/// Text that `preview` wrote for more bytes than it shows.
fn is_long_preview(text: &str) -> bool {
    let Some(size) = text
        .strip_prefix("0x")
        .and_then(|rest| rest.split_at_checked(PREVIEW_BYTES * 2))
        .filter(|(hex, _)| hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|(_, rest)| rest.strip_prefix("… ("))
        .and_then(|rest| rest.strip_suffix(" bytes)"))
    else {
        return false;
    };

    !size.is_empty() && size.bytes().all(|b| b.is_ascii_digit())
}

const PREVIEW_BYTES: usize = 32;

/// `0x` plus the first 32 bytes in hex.
pub fn binary_preview(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut hex = String::with_capacity(PREVIEW_BYTES * 2);

    for byte in &bytes[..bytes.len().min(PREVIEW_BYTES)] {
        let _ = write!(hex, "{byte:02X}");
    }

    preview(&hex, bytes.len())
}

/// All bytes as hex, for files.
pub fn hex_text(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut text = String::with_capacity(2 + bytes.len() * 2);
    text.push_str("0x");

    for byte in bytes {
        text.push(DIGITS[usize::from(byte >> 4)].into());
        text.push(DIGITS[usize::from(byte & 15)].into());
    }

    text
}

/// `binary_preview` for bytes already written as hex; reads only what it shows.
pub fn hex_preview(hex: &str) -> String {
    let shown = hex.get(..PREVIEW_BYTES * 2).unwrap_or(hex);
    preview(&shown.to_ascii_uppercase(), hex.len() / 2)
}

fn preview(hex: &str, bytes: usize) -> String {
    if bytes > PREVIEW_BYTES {
        format!("0x{hex}… ({bytes} bytes)")
    } else {
        format!("0x{hex}")
    }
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
        let mut batch = table.empty_like();
        batch.push_row([Some("日本語")]);
        batch.push_row([None]);
        table.append(batch);
        let mut batch = table.empty_like();
        batch.push_row([None]);
        batch.push_row([Some("")]);
        batch.push_row([Some("é🚀")]);
        table.append(batch);

        assert_eq!(table.row_count(), 5);
        assert_eq!(table.get(0, 0), Some("日本語"));
        assert_eq!(table.get(1, 0), None);
        assert_eq!(table.get(2, 0), None);
        assert!(table.is_null(2, 0));
        assert_eq!(table.get(3, 0), Some(""));
        assert!(!table.is_null(3, 0));
        assert_eq!(table.get(4, 0), Some("é🚀"));
        assert!(table.is_null(5, 0));
        assert_eq!(table.get(5, 0), None);
    }

    #[test]
    fn adopts_first_batch_buffers() {
        let mut table = ResultTable::new(vec![meta("a")]);
        let mut batch = table.empty_like();
        batch.push_row([Some("é🚀")]);
        batch.shrink();
        let text = batch.cells[0].text.as_ptr();
        let ends = batch.cells[0].ends.as_ptr();

        table.append(batch);

        assert_eq!(table.cells[0].text.as_ptr(), text);
        assert_eq!(table.cells[0].ends.as_ptr(), ends);
    }

    #[test]
    fn stores_each_cell_offset_and_null_in_four_bytes() {
        let mut table = ResultTable::new(vec![meta("a"), meta("b")]);
        for _ in 0..64 {
            table.push_row([None, Some("")]);
        }
        table.shrink();

        assert_eq!(table.bytes(), 64 * 2 * 4);
        assert_eq!(table.text_bytes(), 64 * 2 * 5);
    }

    #[test]
    #[should_panic(expected = "result column text exceeds the offset limit")]
    fn rejects_offsets_that_would_overlap_the_null_flag() {
        end_offset(NULL_FLAG as usize);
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
        assert_eq!(hex_preview("dead"), "0xDEAD");
        assert_eq!(hex_preview(&"00".repeat(40)), preview);
        assert!(is_shortened(&preview));
        assert!(!is_shortened(&binary_preview(&[0u8; PREVIEW_BYTES])));
        assert!(!is_shortened(""));
        assert!(!is_shortened("0x日本語"));
    }

    #[test]
    fn counts_shortened_cells() {
        let mut table = ResultTable::new(vec![meta("a"), meta("b")]);
        let long = "é".repeat(CELL_CUT_BYTES);
        table.push_cells([Some(cut_long(&long)), None]);
        table.push_cells([Some(cut_long("short …(cut)")), Some(binary_preview(&[7; 33]).into())]);
        assert_eq!(table.shortened_cells(), 2);
    }

    #[test]
    fn unicode_survives() {
        let mut table = ResultTable::new(vec![meta("a")]);
        table.push_row([Some("日本語 🚀")]);
        assert_eq!(table.get(0, 0), Some("日本語 🚀"));
    }
}
