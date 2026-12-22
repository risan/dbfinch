//! Query history: the last 500 runs per connection, one JSON line each.

use std::collections::HashMap;
use std::io::Write;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::AppDirs;
use crate::sqltext::contains_ignore_case;

pub const KEEP: usize = 500;
/// Longer scripts are not kept: history is for queries, not dumps.
const MAX_SQL: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Unix seconds.
    pub at: i64,
    pub database: String,
    pub sql: String,
    pub ok: bool,
    pub ms: u64,
}

struct Loaded {
    entries: Vec<Entry>,
    /// Lines in the file: appends make it grow past `entries`.
    lines: usize,
}

pub struct History {
    dirs: AppDirs,
    loaded: HashMap<String, Loaded>,
}

impl History {
    pub fn new(dirs: AppDirs) -> Self {
        Self {
            dirs,
            loaded: HashMap::new(),
        }
    }

    /// Entries for a connection, newest last.
    pub fn entries(&mut self, connection: &str) -> &[Entry] {
        if !self.loaded.contains_key(connection) {
            let loaded = self.read(connection);
            self.loaded.insert(connection.to_owned(), loaded);
        }

        &self.loaded[connection].entries
    }

    fn read(&self, connection: &str) -> Loaded {
        let Ok(text) = std::fs::read_to_string(self.dirs.history_file(connection)) else {
            return Loaded {
                entries: Vec::new(),
                lines: 0,
            };
        };

        let mut lines = 0;
        let mut entries: Vec<Entry> = Vec::new();

        for line in text.lines() {
            lines += 1;

            if let Ok(entry) = serde_json::from_str::<Entry>(line) {
                entries.push(entry);
            }
        }

        // The file is append-only between rewrites: a repeat moves to the end.
        let mut seen = std::collections::HashSet::new();
        let last: Vec<bool> = entries
            .iter()
            .rev()
            .map(|e| seen.insert((e.sql.as_str(), e.database.as_str())))
            .collect();
        let mut last = last.into_iter().rev();
        entries.retain(|_| last.next().unwrap_or(true));
        entries.drain(..entries.len().saturating_sub(KEEP));

        Loaded { entries, lines }
    }

    pub fn add(&mut self, connection: &str, database: &str, sql: &str, ok: bool, elapsed: Duration) {
        if connection.is_empty() || sql.len() > MAX_SQL {
            return;
        }

        let entry = Entry {
            at: time::OffsetDateTime::now_utc().unix_timestamp(),
            database: database.to_owned(),
            sql: sql.to_owned(),
            ok,
            ms: elapsed.as_millis() as u64,
        };

        self.entries(connection);
        let loaded = self.loaded.get_mut(connection).expect("loaded above");
        let entries = &mut loaded.entries;

        // Running the same text again moves it to the end instead of repeating it.
        entries.retain(|e| e.sql != entry.sql || e.database != entry.database);
        entries.push(entry.clone());

        entries.drain(..entries.len().saturating_sub(KEEP));

        // Appending is cheap; rewrite once the file holds many stale lines.
        if loaded.lines >= KEEP + KEEP / 5 {
            self.rewrite(connection);
            return;
        }

        let path = self.dirs.history_file(connection);

        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path)
            && let Ok(line) = serde_json::to_string(&entry)
            && writeln!(file, "{line}").is_ok()
        {
            loaded.lines += 1;
        }
    }

    fn rewrite(&mut self, connection: &str) {
        let Some(loaded) = self.loaded.get_mut(connection) else {
            return;
        };

        let text: String = loaded
            .entries
            .iter()
            .filter_map(|e| serde_json::to_string(e).ok())
            .map(|line| line + "\n")
            .collect();
        let path = self.dirs.history_file(connection);
        let tmp = path.with_extension("tmp");

        if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
            loaded.lines = loaded.entries.len();
        }
    }

    /// Newest first, filtered by every word of the query.
    pub fn search(&mut self, connection: &str, query: &str) -> Vec<&Entry> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        self.entries(connection)
            .iter()
            .rev()
            .filter(|e| {
                // The dialog searches on every frame it draws.
                words.iter().all(|word| contains_ignore_case(&e.sql, word))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TestDir;

    fn dirs() -> (TestDir, AppDirs) {
        let temp = TestDir::new();
        let dirs = temp.dirs();
        std::fs::create_dir(dirs.root.join("history")).unwrap();
        (temp, dirs)
    }

    #[test]
    fn keeps_last_500_and_survives_reload() {
        let (_temp, dirs) = dirs();
        let mut history = History::new(dirs.clone());

        for i in 0..520 {
            history.add("c1", "db", &format!("select {i}"), true, Duration::from_millis(3));
        }

        assert_eq!(history.entries("c1").len(), KEEP);
        let mut reloaded = History::new(dirs.clone());
        let entries = reloaded.entries("c1");
        assert_eq!(entries.len(), KEEP);
        assert_eq!(entries.last().unwrap().sql, "select 519");
        assert_eq!(entries.first().unwrap().sql, "select 20");
    }

    #[test]
    fn repeats_do_not_grow_the_file_without_bound() {
        let (_temp, dirs) = dirs();
        let mut history = History::new(dirs.clone());

        for _ in 0..KEEP {
            history.add("c1", "db", "select 1", true, Duration::ZERO);
            history.add("c1", "db", "select 2", true, Duration::ZERO);
        }

        let lines = std::fs::read_to_string(dirs.history_file("c1"))
            .unwrap()
            .lines()
            .count();
        assert!(lines <= KEEP + KEEP / 5, "{lines} lines");
        let mut reloaded = History::new(dirs.clone());
        assert_eq!(reloaded.entries("c1").len(), 2);
        assert_eq!(reloaded.entries("c1")[1].sql, "select 2");
    }

    #[test]
    fn search_matches_all_words_newest_first() {
        let (_temp, dirs) = dirs();
        let mut history = History::new(dirs.clone());
        history.add("c1", "db", "SELECT * FROM dealers", true, Duration::ZERO);
        history.add("c1", "db", "SELECT * FROM agreements", true, Duration::ZERO);
        history.add("c1", "db", "select id from dealers where x", false, Duration::ZERO);
        let found = history.search("c1", "dealers select");
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].sql, "select id from dealers where x");
        history.add("c1", "db", "SELECT * FROM dealers", true, Duration::ZERO);
        assert_eq!(history.search("c1", "").len(), 3);
        assert_eq!(history.search("c1", "")[0].sql, "SELECT * FROM dealers");
    }
}
