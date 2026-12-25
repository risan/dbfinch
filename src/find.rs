//! Finds and replaces plain text in the SQL editor.
//!
//! Text ranges are bytes, the editor's cursor counts characters: a match has both.

use std::collections::VecDeque;
use std::ops::Range;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    /// Upper and lower case must match.
    pub case: bool,
    /// No letter, digit or `_` right before or after the match.
    pub word: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    pub bytes: Range<usize>,
    pub chars: Range<usize>,
    /// 0-based, where the match starts. The column counts characters.
    pub line: usize,
    pub column: usize,
}

/// Where a compared character comes from. One character of the text can
/// become several when its case is ignored, such as `İ`.
#[derive(Clone, Copy)]
struct Origin {
    byte: usize,
    char: usize,
    line: usize,
    column: usize,
    first: bool,
}

/// Every match from left to right. Matches do not overlap.
pub fn matches(text: &str, query: &Query) -> Vec<Match> {
    let mut wanted = Vec::new();

    for c in query.text.chars() {
        fold(c, query.case, |c| wanted.push(c));
    }

    let mut found = Vec::new();

    if wanted.is_empty() {
        return found;
    }

    // Knuth-Morris-Pratt: the time does not depend on how much the text repeats.
    let fallback = fallback_table(&wanted);
    let word_start = query.word && query.text.chars().next().is_some_and(is_word);
    let word_end = query.word && query.text.chars().next_back().is_some_and(is_word);
    let mut origins: VecDeque<Origin> = VecDeque::with_capacity(wanted.len() + 1);
    let mut matched = 0;
    let (mut line, mut column) = (0, 0);

    for (index, (byte, c)) in text.char_indices().enumerate() {
        let end = byte + c.len_utf8();
        let mut first = true;
        let mut complete = false;

        fold(c, query.case, |folded| {
            if origins.len() == wanted.len() {
                origins.pop_front();
            }

            origins.push_back(Origin {
                byte,
                char: index,
                line,
                column,
                first,
            });
            first = false;

            if matched == wanted.len() {
                matched = fallback[matched - 1];
            }

            while matched > 0 && wanted[matched] != folded {
                matched = fallback[matched - 1];
            }

            if wanted[matched] == folded {
                matched += 1;
            }

            // Only the last part of a character can end a match.
            complete = matched == wanted.len();
        });

        if complete
            && let Some(start) = origins.front().filter(|origin| origin.first)
            && !(word_start && text[..start.byte].chars().next_back().is_some_and(is_word))
            && !(word_end && text[end..].chars().next().is_some_and(is_word))
        {
            found.push(Match {
                bytes: start.byte..end,
                chars: start.char..index + 1,
                line: start.line,
                column: start.column,
            });
            matched = 0;
        }

        if c == '\n' {
            line += 1;
            column = 0;
        } else {
            column += 1;
        }
    }

    found
}

fn fold(c: char, case: bool, mut each: impl FnMut(char)) {
    if case {
        each(c);
    } else if c.is_ascii() {
        each(c.to_ascii_lowercase());
    } else {
        c.to_lowercase().for_each(each);
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// For each length, how much of the start is also at the end.
fn fallback_table(wanted: &[char]) -> Vec<usize> {
    let mut table = vec![0; wanted.len()];
    let mut length = 0;

    for index in 1..wanted.len() {
        while length > 0 && wanted[index] != wanted[length] {
            length = table[length - 1];
        }

        if wanted[index] == wanted[length] {
            length += 1;
        }

        table[index] = length;
    }

    table
}

fn ordered((a, b): (usize, usize)) -> (usize, usize) {
    (a.min(b), a.max(b))
}

/// The first match from the end of the selection (in characters), or the first of all.
pub fn next(found: &[Match], selection: (usize, usize)) -> Option<usize> {
    let (_, end) = ordered(selection);
    let index = found.partition_point(|m| m.chars.start < end);
    (!found.is_empty()).then_some(index % found.len().max(1))
}

/// The last match before the selection, or the last of all.
pub fn previous(found: &[Match], selection: (usize, usize)) -> Option<usize> {
    let (start, _) = ordered(selection);
    let index = found.partition_point(|m| m.chars.end <= start);
    index.checked_sub(1).or(found.len().checked_sub(1))
}

/// The match that is exactly the selection.
pub fn current(found: &[Match], selection: (usize, usize)) -> Option<usize> {
    let (start, end) = ordered(selection);
    let index = found.partition_point(|m| m.chars.start < start);
    found
        .get(index)
        .is_some_and(|m| m.chars == (start..end))
        .then_some(index)
}

pub fn replace_all(text: &str, found: &[Match], with: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;

    for m in found {
        out.push_str(&text[copied..m.bytes.start]);
        out.push_str(with);
        copied = m.bytes.end;
    }

    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn query(text: &str) -> Query {
        Query {
            text: text.to_owned(),
            ..Query::default()
        }
    }

    fn exact(text: &str) -> Query {
        Query {
            case: true,
            ..query(text)
        }
    }

    fn word(text: &str) -> Query {
        Query {
            word: true,
            ..query(text)
        }
    }

    fn chars(text: &str, query: &Query) -> Vec<(usize, usize)> {
        let found = matches(text, query);
        found.iter().map(|m| (m.chars.start, m.chars.end)).collect()
    }

    #[test]
    fn finds_every_match() {
        assert_eq!(chars("id, x, id, y id", &query("id")), [(0, 2), (7, 9), (13, 15)]);
        assert_eq!(chars("aaaaa", &query("aa")), [(0, 2), (2, 4)]);
        // The start of a match can be inside a failed one.
        assert_eq!(chars("aab aaab", &query("aab")), [(0, 3), (5, 8)]);
        assert_eq!(chars("ababac", &query("abac")), [(2, 6)]);
        assert!(chars("abc", &query("")).is_empty());
        assert!(chars("", &query("a")).is_empty());
        assert!(chars("ab", &query("abc")).is_empty());
    }

    #[test]
    fn positions_are_right_after_wide_characters() {
        let text = "é東京 total\n😀 total Total\r\n\ntotal";
        let found = matches(text, &query("total"));
        let places: Vec<_> = found.iter().map(|m| (m.line, m.column)).collect();
        assert_eq!(places, [(0, 4), (1, 2), (1, 8), (3, 0)]);

        for m in &found {
            assert!(text[m.bytes.clone()].eq_ignore_ascii_case("total"));
            let by_char: String = text.chars().skip(m.chars.start).take(m.chars.len()).collect();
            assert_eq!(by_char, text[m.bytes.clone()]);
        }

        assert_eq!(chars(text, &query("東京")), [(1, 3)]);
        assert_eq!(chars(text, &query("😀")), [(10, 11)]);
    }

    #[test]
    fn ignores_case_beyond_ascii() {
        assert_eq!(chars("ÜNAL ünal", &query("Ünal")), [(0, 4), (5, 9)]);
        assert_eq!(chars("ÜNAL ünal", &exact("ünal")), [(5, 9)]);
        // İ becomes two characters in lower case. Ranges stay those of the text.
        assert_eq!(chars("İİ id İ", &query("ID")), [(3, 5)]);
        assert_eq!(chars("İİ", &query("İ")), [(0, 1), (1, 2)]);
        assert!(chars("İ", &query("i")).is_empty(), "not half of a character");
        assert!(chars("İ", &query("\u{307}")).is_empty(), "not half of a character");
    }

    #[test]
    fn whole_words() {
        assert_eq!(chars("id, user_id, id2, (id) éid", &word("id")), [(0, 2), (19, 21)]);
        assert_eq!(chars("a=@id @id2", &word("@id")), [(2, 5)]);
        assert_eq!(chars("f(a)b", &word("(a)")), [(1, 4)]);
        // A refused match does not hide the next one.
        assert_eq!(chars("xaa aa", &word("aa")), [(4, 6)]);
    }

    #[test]
    fn goes_around() {
        let found = matches("ab ab ab", &query("ab"));
        assert_eq!(next(&found, (0, 0)), Some(0));
        assert_eq!(next(&found, (0, 2)), Some(1));
        assert_eq!(next(&found, (2, 0)), Some(1), "selected backwards");
        assert_eq!(next(&found, (1, 1)), Some(1));
        assert_eq!(next(&found, (8, 6)), Some(0));
        assert_eq!(previous(&found, (3, 5)), Some(0));
        assert_eq!(previous(&found, (5, 3)), Some(0));
        assert_eq!(previous(&found, (4, 4)), Some(0));
        assert_eq!(previous(&found, (0, 2)), Some(2));
        assert_eq!(previous(&found, (8, 8)), Some(2));
        assert_eq!(current(&found, (5, 3)), Some(1));
        assert_eq!(current(&found, (3, 4)), None);
        assert_eq!(current(&found, (3, 3)), None);

        for step in [next, previous, current] {
            assert_eq!(step(&[], (0, 0)), None);
        }
    }

    #[test]
    fn replaces_all_once() {
        let replace = |text: &str, from: &str, to: &str| replace_all(text, &matches(text, &query(from)), to);
        assert_eq!(replace("a b A", "a", "aa"), "aa b aa");
        assert_eq!(replace("a b a", "a", ""), " b ");
        assert_eq!(replace("é東京é", "東京", "😀"), "é😀é");
        assert_eq!(replace("abc", "x", "y"), "abc");
    }

    #[test]
    fn is_fast_on_a_large_text() {
        let many = "id, name; ".repeat(200_000);
        // Repeats almost the same for a long time, and never matches.
        let near = "(1,'abc'),".repeat(200_000);
        let long = format!("{}x", "(1,'abc'),".repeat(20));

        let started = Instant::now();
        assert_eq!(matches(&many, &query("id")).len(), 200_000);
        assert_eq!(matches(&near, &query(&long)).len(), 0);
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    }
}
