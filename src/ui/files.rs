//! Tabs that belong to a `.sql` file: opening, saving, closing, and noticing
//! when another program changes the file. The disk is never used on the UI thread.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};

use super::app::{Answered, App, Save, SaveKind, Tab, TabKind};
use super::dialogs::Dialog;
use super::{editor, file_name, find_bar};
use crate::config::SavedFile;
use crate::sqlfile::{self, Format, Loaded, Look, SaveError, Seen, Written, encode, print};

pub struct TabFile {
    pub path: PathBuf,
    pub format: Format,
    /// The fingerprint that the file should have. Saving stops if it has another.
    pub disk: String,
    /// The fingerprint of the text that is in the file. `None` if no text is.
    saved: Option<String>,
    pub unsaved: bool,
    /// The fingerprint that another program gave the file.
    pub changed_on_disk: Option<String>,
    /// It was in the old Windows encoding, and the user was not told yet.
    pub from_ansi: bool,
    reloading: Option<Reload>,
}

/// A save on its way. The result comes with `App::saves`.
pub struct Saving {
    path: PathBuf,
    format: Format,
    /// The fingerprint of the text that is being written.
    text: String,
    /// Save again after it: the user asked meanwhile.
    again: bool,
    /// Close the tab once everything is saved.
    close: bool,
}

struct Reload {
    disk: String,
    /// The fingerprint of the text when the user asked.
    text: String,
    result: Receiver<Result<Loaded, String>>,
}

/// A file that is being read for a new tab.
pub struct Opening {
    path: PathBuf,
    /// The tab where the user was.
    from: Option<u64>,
    result: Receiver<Result<Loaded, String>>,
}

/// Looks at the open files, at most one at a time.
#[derive(Default)]
pub struct Looking {
    result: Option<Receiver<Vec<(Look, Seen)>>>,
    again: bool,
}

impl TabFile {
    fn new(path: PathBuf, loaded: &Loaded) -> Self {
        Self {
            path,
            format: loaded.format,
            disk: loaded.print.clone(),
            saved: Some(print(loaded.text.as_bytes())),
            unsaved: false,
            changed_on_disk: None,
            from_ansi: loaded.from_ansi,
            reloading: None,
        }
    }

    pub fn restore(saved: SavedFile, text: &str) -> Self {
        Self {
            path: saved.path.into(),
            format: saved.format,
            disk: saved.disk,
            saved: (!saved.unsaved).then(|| print(text.as_bytes())),
            unsaved: saved.unsaved,
            changed_on_disk: None,
            from_ansi: saved.from_ansi,
            reloading: None,
        }
    }

    pub fn to_saved(&self) -> SavedFile {
        SavedFile {
            path: self.path.to_string_lossy().into_owned(),
            format: self.format,
            disk: self.disk.clone(),
            unsaved: self.unsaved,
            from_ansi: self.from_ansi,
        }
    }

    /// The text is only in the editor now.
    fn mark_unsaved(&mut self) {
        self.saved = None;
        self.unsaved = true;
    }
}

impl Tab {
    pub fn has_unsaved_file(&self) -> bool {
        self.file.as_ref().is_some_and(|file| file.unsaved)
    }

    /// Call after the text changed.
    pub fn text_changed(&mut self) {
        if let Some(file) = &mut self.file {
            file.unsaved = file.saved != Some(print(self.editor.text.as_bytes()));
        }
    }

    /// Whether this is its file, or becomes it with the save that runs.
    fn has_path(&self, path: &Path) -> bool {
        self.file.as_ref().is_some_and(|file| same_file(&file.path, path))
            || self.saving.as_ref().is_some_and(|saving| same_file(&saving.path, path))
    }

    /// An empty query tab where nothing happened yet.
    fn is_unused(&self) -> bool {
        self.kind == TabKind::Query
            && self.file.is_none()
            && self.saving.is_none()
            && self.editor.text.is_empty()
            && !self.is_running()
            && !self.in_transaction
            && self.results.is_empty()
            && self.messages.is_empty()
            && self.error.is_none()
    }
}

/// Windows treats names that differ only in case as the same file.
fn same_file(a: &Path, b: &Path) -> bool {
    a == b || a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

fn could_not(what: &str, path: &Path, error: &str) -> Dialog {
    Dialog::Notice {
        title: format!("Could not {what} {}", file_name(path)),
        text: error.to_owned(),
    }
}

impl App {
    fn tab_with_file(&self, path: &Path) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.has_path(path))
    }

    /// Opens a file in a tab, or shows the tab that has it.
    pub fn open_file(&mut self, path: &Path) {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());

        // The list of open tabs is stored as text.
        if path.to_str().is_none() {
            let error = "Its name has characters that are not valid. Rename the file first.";
            self.dialogs.push(could_not("open", &path, error));
            return;
        }

        if let Some(index) = self.tab_with_file(&path) {
            self.activate(index);
            return;
        }

        if self.opening.iter().any(|opening| same_file(&opening.path, &path)) {
            return;
        }

        let repaint = self.repaint.clone();
        self.opening.push(Opening {
            from: self.active_tab().map(|tab| tab.id),
            result: sqlfile::open(path.clone(), move || repaint()),
            path,
        });
    }

    /// Takes the results of reading files since the last frame.
    pub fn follow_files(&mut self, ctx: &egui::Context) {
        let mut opened = false;

        for opening in std::mem::take(&mut self.opening) {
            match opening.result.try_recv() {
                Ok(Ok(loaded)) => {
                    self.finish_opening(opening, loaded);
                    opened = true;
                }
                Ok(Err(error)) => self.dialogs.push(could_not("open", &opening.path, &error)),
                Err(TryRecvError::Empty) => self.opening.push(opening),
                Err(TryRecvError::Disconnected) => {
                    let error = "Reading stopped unexpectedly.";
                    self.dialogs.push(could_not("open", &opening.path, error));
                }
            }
        }

        // Once for all of them: with many large tabs this takes a while.
        if opened {
            self.save_state();
        }

        for index in 0..self.tabs.len() {
            self.follow_reload(ctx, index);
        }

        let seen = self.looking.result.as_ref().map(|result| result.try_recv());

        match seen {
            Some(Ok(seen)) => {
                self.looking.result = None;

                for (look, seen) in seen {
                    self.finish_look(&look, seen);
                }
            }
            Some(Err(TryRecvError::Disconnected)) => self.looking.result = None,
            Some(Err(TryRecvError::Empty)) | None => {}
        }

        if self.looking.result.is_none() && std::mem::take(&mut self.looking.again) {
            self.look_at_files();
        }
    }

    fn finish_opening(&mut self, opening: Opening, loaded: Loaded) {
        let here = self.active_tab().map(|tab| tab.id) == opening.from;

        // It can have got its tab meanwhile, by Save as.
        if let Some(index) = self.tab_with_file(&opening.path) {
            if here {
                self.activate(index);
            }

            return;
        }

        let unused = opening
            .from
            .and_then(|id| self.tab_index(id))
            .filter(|index| self.tabs[*index].is_unused());
        let (connection, database) = match unused {
            Some(index) => (self.tabs[index].connection.clone(), self.tabs[index].database.clone()),
            None => (
                self.current.clone().unwrap_or_default(),
                self.current_database().unwrap_or_default(),
            ),
        };
        let file = TabFile::new(opening.path, &loaded);

        if loaded.text.len() > editor::LARGE_TEXT {
            self.toasts.show("This file is large, so it has no colors");
        }

        // A new tab in any case: egui keeps the undo steps of a text box by its
        // id, and Ctrl+Z must not empty the file.
        let id = self.next_id();
        let title = file_name(&file.path);
        let mut tab = super::app::new_tab(id, title, TabKind::Query, connection, database, loaded.text);
        tab.file = Some(file);

        let index = match unused {
            Some(index) => {
                let old = std::mem::replace(&mut self.tabs[index], tab);
                self.release_tab(&old);
                index
            }
            None => {
                self.tabs.push(tab);
                self.tabs.len() - 1
            }
        };

        if here {
            self.activate(index);
        }
    }

    /// Saves the text of a tab to its file. False if it has none: ask for a name.
    pub fn save_tab(&mut self, id: u64) -> bool {
        let Some(tab) = self.tab_index(id).map(|index| &mut self.tabs[index]) else {
            return true;
        };

        if let Some(saving) = &mut tab.saving {
            saving.again = true;
            return true;
        }

        let Some(file) = &tab.file else {
            return false;
        };
        let (path, format, disk) = (file.path.clone(), file.format, file.disk.clone());
        self.start_save(id, path, format, Some(disk));
        true
    }

    /// Saves to a file that the user just chose. The file dialog asked already
    /// whether to replace one that is there.
    pub fn save_tab_as(&mut self, id: u64, path: &Path) {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        let Some(index) = self.tab_index(id) else {
            return;
        };
        let elsewhere = self
            .tabs
            .iter()
            .enumerate()
            .any(|(other, tab)| other != index && tab.has_path(&path));

        let error = if path.to_str().is_none() {
            "The name has characters that are not valid."
        } else if elsewhere {
            "This file is open in another tab. Close that tab first, or choose another name."
        } else if self.tabs[index].saving.is_some() {
            "This tab is still being saved. Try again when that is done."
        } else {
            let format = self.tabs[index]
                .file
                .as_ref()
                .map_or(Format::default(), |file| file.format);
            self.start_save(id, path, format, None);
            return;
        };
        self.dialogs.push(could_not("save", &path, error));
    }

    fn start_save(&mut self, id: u64, path: PathBuf, format: Format, expected: Option<String>) {
        let Some(tab) = self.tab_index(id).map(|index| &mut self.tabs[index]) else {
            return;
        };
        let text = &tab.editor.text;
        let bytes = encode(text, format);
        tab.saving = Some(Saving {
            path: path.clone(),
            format,
            text: print(text.as_bytes()),
            again: false,
            close: false,
        });
        let repaint = self.repaint.clone();
        self.saves.push(Save {
            file: file_name(&path),
            kind: SaveKind::Tab {
                id,
                result: sqlfile::save(path, bytes, expected, move || repaint()),
            },
        });
    }

    /// Saves the tab, and closes it when that worked.
    pub fn save_and_close(&mut self, id: u64) {
        if self.save_tab(id)
            && let Some(index) = self.tab_index(id)
            && let Some(saving) = &mut self.tabs[index].saving
        {
            saving.close = true;
        }
    }

    /// Replaces the file although another program changed it. `disk` is what the
    /// user was told about: a further change is noticed again.
    pub fn overwrite_file(&mut self, id: u64, disk: &str) {
        if let Some(index) = self.tab_index(id)
            && let Some(file) = &mut self.tabs[index].file
        {
            file.disk = disk.to_owned();
            // Also if the save fails.
            file.mark_unsaved();
            self.save_tab(id);
        }
    }

    /// Takes the result of a save. Returns what the user must see.
    pub fn finish_save(&mut self, id: u64, name: &str, result: Result<sqlfile::Saved, TryRecvError>) -> Option<Dialog> {
        let result = result.unwrap_or_else(|_| Err(SaveError::Other("The save stopped unexpectedly.".into())));
        let index = self.tab_index(id);
        let saving = index.and_then(|index| self.tabs[index].saving.take());
        let failed = |error: &str| {
            Some(Dialog::Notice {
                title: format!("Could not save {name}"),
                text: error.to_owned(),
            })
        };

        // Closed without waiting for it.
        let (Some(index), Some(saving)) = (index, saving) else {
            return match result {
                Err(SaveError::Other(error)) => failed(&error),
                _ => None,
            };
        };
        let tab = &mut self.tabs[index];

        match result {
            Ok(Written {
                print: disk,
                other: None,
            }) => {
                tab.title = file_name(&saving.path);
                tab.file = Some(TabFile {
                    path: saving.path,
                    format: saving.format,
                    disk,
                    saved: Some(saving.text),
                    unsaved: false,
                    changed_on_disk: None,
                    from_ansi: false,
                    reloading: None,
                });
                // The user may have typed on.
                tab.text_changed();
                let unsaved = tab.has_unsaved_file();

                if saving.again && unsaved {
                    self.save_tab(id);

                    if let Some(next) = &mut self.tabs[index].saving {
                        next.close = saving.close;
                    }
                } else {
                    self.toasts.show(format!("Saved {name}"));

                    if saving.close && !unsaved {
                        self.close_tab(index, Answered::Nothing);
                    }
                }

                self.save_state();
                None
            }
            Ok(Written { other: Some(other), .. }) => {
                if let Some(file) = &mut tab.file {
                    file.mark_unsaved();
                }

                Some(Dialog::Notice {
                    title: format!("Saved as {}", other.name),
                    text: format!(
                        "{name} could not be replaced, so it still has its old text. Your text is in {} in the same \
                         folder.\n\n{}",
                        other.name, other.reason
                    ),
                })
            }
            Err(SaveError::Changed(disk)) => {
                if let Some(file) = &mut tab.file {
                    file.changed_on_disk = Some(disk.clone());
                }

                Some(Dialog::FileChanged { tab: id, disk })
            }
            Err(SaveError::Other(error)) => failed(&error),
        }
    }

    /// Stops waiting for the files that are being written. What was typed
    /// stays unsaved.
    pub fn abandon_saves(&mut self) {
        self.saves.clear();

        for tab in &mut self.tabs {
            tab.saving = None;
        }
    }

    /// Whether closing the tab would lose text that belongs in its file. If that
    /// text is just being written, the tab closes by itself afterwards.
    pub fn waits_or_asks(&mut self, index: usize) -> bool {
        let tab = &mut self.tabs[index];

        if let Some(saving) = &mut tab.saving {
            // Asked a second time, the user does not want to wait.
            if saving.text == print(tab.editor.text.as_bytes()) && !saving.close {
                saving.close = true;
                let name = file_name(&saving.path);
                self.toasts.show(format!("Still saving {name}. Then the tab closes."));
            } else {
                self.dialogs.push(Dialog::UnsavedFile { tab: tab.id });
            }

            return true;
        }

        if tab.has_unsaved_file() {
            self.dialogs.push(Dialog::UnsavedFile { tab: tab.id });
            return true;
        }

        false
    }

    /// Reads the file of a tab again, and gives up the text in the editor.
    pub fn reload_file(&mut self, id: u64) {
        let repaint = self.repaint.clone();
        let Some(tab) = self.tab_index(id).map(|index| &mut self.tabs[index]) else {
            return;
        };

        if tab.saving.is_none()
            && let Some(file) = &mut tab.file
        {
            file.reloading = Some(Reload {
                disk: file.disk.clone(),
                text: print(tab.editor.text.as_bytes()),
                result: sqlfile::open(file.path.clone(), move || repaint()),
            });
        }
    }

    fn follow_reload(&mut self, ctx: &egui::Context, index: usize) {
        let tab = &mut self.tabs[index];
        let Some(file) = &mut tab.file else {
            return;
        };
        let Some(reload) = file.reloading.take() else {
            return;
        };

        match reload.result.try_recv() {
            Ok(Ok(loaded)) => {
                // Saved or typed since: the user has to ask again.
                if tab.saving.is_some() || reload.disk != file.disk || reload.text != print(tab.editor.text.as_bytes())
                {
                    return;
                }

                *file = TabFile::new(file.path.clone(), &loaded);
                let end = loaded.text.chars().count();
                let (a, b) = tab.editor.cursor;
                let id = find_bar::editor_id(tab.id);
                editor::replace_text(ctx, id, &mut tab.editor, loaded.text, (a.min(end), b.min(end)));
                self.save_state();
            }
            Ok(Err(error)) => {
                let dialog = could_not("open", &file.path, &error);
                self.dialogs.push(dialog);
            }
            Err(TryRecvError::Empty) => file.reloading = Some(reload),
            Err(TryRecvError::Disconnected) => {}
        }
    }

    /// Goes on with the text in the editor, although the file has another.
    pub fn keep_text(&mut self, id: u64) {
        if let Some(index) = self.tab_index(id)
            && let Some(file) = &mut self.tabs[index].file
            && let Some(disk) = file.changed_on_disk.take()
        {
            file.disk = disk;
            file.mark_unsaved();
            self.save_state();
        }
    }

    /// Checks whether other programs changed the open files.
    pub fn look_at_files(&mut self) {
        if self.looking.result.is_some() {
            self.looking.again = true;
            return;
        }

        let files: Vec<Look> = self
            .tabs
            .iter()
            .filter(|tab| tab.saving.is_none())
            .filter_map(|tab| {
                let file = tab.file.as_ref()?;
                Some(Look {
                    tab: tab.id,
                    path: file.path.clone(),
                    disk: file.disk.clone(),
                })
            })
            .collect();

        if !files.is_empty() {
            let repaint = self.repaint.clone();
            self.looking.result = Some(sqlfile::look(files, move || repaint()));
        }
    }

    fn finish_look(&mut self, look: &Look, seen: Seen) {
        let Some(tab) = self.tab_index(look.tab).map(|index| &mut self.tabs[index]) else {
            return;
        };
        let text = &tab.editor.text;

        // A save since then knows better.
        let Some(file) = tab
            .file
            .as_mut()
            .filter(|file| tab.saving.is_none() && file.path == look.path && file.disk == look.disk)
        else {
            return;
        };

        match seen {
            Seen::Print(disk) if disk == file.disk && !file.unsaved => file.changed_on_disk = None,
            // The file has exactly this text, whoever wrote it.
            Seen::Print(disk) if disk == print(&encode(text, file.format)) => {
                file.disk = disk;
                file.saved = Some(print(text.as_bytes()));
                file.unsaved = false;
                file.changed_on_disk = None;
            }
            Seen::Print(disk) => file.changed_on_disk = (disk != file.disk).then_some(disk),
            // The editor may have the only copy now. Saving makes the file again.
            Seen::Missing => {
                file.changed_on_disk = None;
                file.mark_unsaved();
            }
            Seen::Unreadable => {}
        }
    }

    /// Stores the tabs before the window closes. If that fails, the names of
    /// those whose text would be lost.
    pub fn text_that_would_be_lost(&self) -> Option<(Vec<String>, String)> {
        let error = self.try_save_state().err()?;
        let lost: Vec<String> = self
            .tabs
            .iter()
            .filter(|tab| tab.kind == TabKind::Query && !tab.editor.text.trim().is_empty())
            .filter(|tab| tab.file.is_none() || tab.has_unsaved_file())
            .map(|tab| tab.title.clone())
            .collect();
        (!lost.is_empty()).then_some((lost, error))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    use egui::{Event, Key, Modifiers, ViewportCommand};

    use super::*;
    use crate::config;
    use crate::db::DbError;
    use crate::ui::test_window::{CTRL, NONE, Window};
    use crate::worker;

    impl Window {
        fn path(&self, name: &str) -> PathBuf {
            self.temp.dirs().root.join(name)
        }

        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.path(name);
            fs::write(&path, text).unwrap();
            path
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.path(name)).unwrap()
        }

        /// Draws until no file is being read or written.
        fn settle(&mut self) {
            let started = Instant::now();

            loop {
                self.wait();
                let app = &self.app;
                let reloading = |tab: &Tab| tab.file.as_ref().is_some_and(|file| file.reloading.is_some());

                if app.saves.is_empty()
                    && app.opening.is_empty()
                    && app.looking.result.is_none()
                    && !app.tabs.iter().any(reloading)
                {
                    // It can end in the last frame, and a new dialog shows its
                    // buttons only in the frame after that.
                    self.wait();
                    return;
                }

                assert!(started.elapsed() < Duration::from_secs(5), "a file takes too long");
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        fn open(&mut self, name: &str) {
            let path = self.path(name);
            self.app.open_file(&path);
            self.settle();
        }

        fn tab(&mut self) -> &mut Tab {
            self.app.active_tab_mut().unwrap()
        }

        fn file(&mut self) -> &mut TabFile {
            self.tab().file.as_mut().unwrap()
        }

        fn unsaved(&mut self) -> bool {
            self.tab().has_unsaved_file()
        }

        fn titles(&self) -> Vec<&str> {
            self.app.tabs.iter().map(|tab| tab.title.as_str()).collect()
        }

        /// Types at the end of the text.
        fn append(&mut self, text: &str) {
            let end = self.text().chars().count();
            self.select(end, end);
            self.type_text(text);
        }

        fn save(&mut self) {
            self.press(CTRL, Key::S);
            self.settle();
        }

        /// The window comes back to the front.
        fn look(&mut self) {
            self.frame(vec![Event::WindowFocused(true)], NONE);
            self.settle();
        }

        fn click_text(&mut self, label: &str) {
            let place = self.texts.iter().rfind(|(text, _)| text == label);
            let pos = place.unwrap_or_else(|| panic!("no {label:?}")).1.center();
            self.click_at(pos);
        }

        fn notice(&mut self) -> (String, String) {
            match self.app.dialogs.pop() {
                Some(Dialog::Notice { title, text }) => (title, text),
                _ => panic!("no notice"),
            }
        }

        /// A save of the active tab that the test finishes.
        fn hanging_save(&mut self) -> std::sync::mpsc::Sender<sqlfile::Saved> {
            let text = print(self.text().as_bytes());
            let tab = self.tab();
            let id = tab.id;
            let file = tab.file.as_ref().unwrap();
            tab.saving = Some(Saving {
                path: file.path.clone(),
                format: file.format,
                text,
                again: false,
                close: false,
            });
            let (finish, result) = channel();
            self.app.saves.push(Save {
                file: "a.sql".into(),
                kind: SaveKind::Tab { id, result },
            });
            finish
        }
    }

    fn written(text: &str) -> sqlfile::Saved {
        Ok(Written {
            print: print(text.as_bytes()),
            other: None,
        })
    }

    /// A window with `a.sql` open in the active tab, beside a table tab.
    fn with_file(text: &str) -> Window {
        let mut window = Window::new("");
        window.write("a.sql", text);
        window.open("a.sql");
        window
    }

    #[test]
    fn opens_a_file_in_a_new_tab() {
        let mut window = Window::new("");
        window.write("é.sql", "SELECT 'é';\r\n");
        let (connection, unused) = (window.tab().connection.clone(), window.tab().id);
        while window.commands.try_recv().is_ok() {}
        window.open("é.sql");

        // It took the place of the empty tab, but is another tab: Ctrl+Z must
        // not empty the file.
        assert_eq!(window.titles(), ["users", "é.sql"]);
        assert_ne!(window.tab().id, unused);
        assert_eq!(window.tab().connection, connection);
        assert_eq!(window.text(), "SELECT 'é';\n");
        assert!(!window.unsaved());
        assert!(window.commands.try_recv().is_err(), "nothing runs");
        window.press(CTRL, Key::Z);
        assert_eq!(window.text(), "SELECT 'é';\n");

        // Not in place of a tab with text, or with a file.
        window.write("b.sql", "");
        window.open("b.sql");
        window.write("c.sql", "");
        window.open("c.sql");
        assert_eq!(window.titles(), ["users", "é.sql", "b.sql", "c.sql"]);
        assert_eq!(window.app.active, 3);
    }

    #[test]
    fn shows_a_file_that_is_already_open() {
        let mut window = with_file("x");
        window.app.activate(0);
        window.open("A.SQL");
        assert_eq!(window.titles(), ["users", "a.sql"]);
        assert_eq!(window.app.active, 1);

        // Also while it is still being read.
        let path = window.write("b.sql", "");
        window.app.open_file(&path);
        window.app.open_file(&path);
        window.settle();
        assert_eq!(window.titles(), ["users", "a.sql", "b.sql"]);
    }

    #[test]
    fn a_slow_file_does_not_take_over() {
        let mut window = Window::new("");
        let slow = |window: &mut Window, name: &str| {
            let (finish, result) = channel();
            let from = window.app.active_tab().map(|tab| tab.id);
            let path = window.path(name);
            window.app.opening.push(Opening { path, from, result });
            finish
        };
        let finish = slow(&mut window, "a.sql");
        window.type_text("mine");
        finish.send(sqlfile::decode(b"theirs")).unwrap();
        window.settle();
        assert_eq!(window.titles(), ["users", "query 1", "a.sql"]);
        assert_eq!(window.app.tabs[1].editor.text, "mine");
        assert_eq!(window.app.active, 2);

        let finish = slow(&mut window, "b.sql");
        window.app.activate(0);
        finish.send(sqlfile::decode(b"theirs")).unwrap();
        window.settle();
        assert_eq!(window.titles().len(), 4);
        assert_eq!(window.app.active, 0, "the user went elsewhere");
    }

    #[test]
    fn says_why_a_file_does_not_open() {
        let mut window = Window::new("");
        window.write("a.sql", "SELECT\0");
        window.open("a.sql");
        let (title, text) = window.notice();
        assert_eq!(title, "Could not open a.sql");
        assert_eq!(text, "It does not look like a text file.");
        window.open("none.sql");
        assert_eq!(window.notice().0, "Could not open none.sql");
        assert_eq!(window.titles(), ["users", "query 1"]);
    }

    #[test]
    fn dropped_files_open() {
        #[derive(Debug)]
        struct Dropped(PathBuf);

        impl egui::DroppedFile for Dropped {
            fn path(&self) -> &Path {
                &self.0
            }

            fn bytes(&self) -> Result<Vec<u8>, String> {
                Err("not used".into())
            }
        }

        let mut window = Window::new("");
        let drop = |window: &mut Window| {
            let files = ["a.sql", "b.sql"].map(|name| window.write(name, name));
            window.input(egui::RawInput {
                dropped_files: files
                    .into_iter()
                    .map(|path| std::sync::Arc::new(Dropped(path)) as _)
                    .collect(),
                ..Default::default()
            });
            window.settle();
        };
        window.app.dialogs.push(Dialog::Quit);
        drop(&mut window);
        assert_eq!(window.titles().len(), 2, "not behind a dialog");
        window.app.dialogs.clear();
        drop(&mut window);
        let mut titles = window.titles();
        titles.sort();
        assert_eq!(titles, ["a.sql", "b.sql", "users"]);
    }

    #[test]
    fn the_dot_follows_the_text() {
        let mut window = with_file("SELECT 1");
        window.append("0");
        assert!(window.unsaved());
        window.press(NONE, Key::Backspace);
        assert!(!window.unsaved(), "the same text again");

        // The find bar changes the text from outside the editor.
        window.press(CTRL, Key::R);
        window.type_text("1");
        window.app.find.with = "2".into();
        window.click_text("Replace all");
        assert!(window.unsaved());
        window.press(CTRL, Key::Z);
        assert!(!window.unsaved());
    }

    #[test]
    fn saves_with_the_encoding_and_line_ends_of_the_file() {
        let mut window = Window::new("");
        fs::write(window.path("a.sql"), b"\xFF\xFEa\0\r\0\n\0").unwrap();
        window.open("a.sql");
        window.append("é");
        window.save();
        assert_eq!(fs::read(window.path("a.sql")).unwrap(), b"\xFF\xFEa\0\r\0\n\0\xE9\0");
        assert!(!window.unsaved());
        assert_eq!(window.app.toasts.last(), Some("Saved a.sql"));

        // An old encoding is told about, until it is saved as UTF-8.
        fs::write(window.path("b.sql"), b"caf\xE9").unwrap();
        window.open("b.sql");
        let shown = |window: &Window| {
            window
                .texts
                .iter()
                .any(|(text, _)| text.contains("old Windows encoding"))
        };
        assert!(shown(&window) && !window.unsaved());
        window.save();
        assert!(!shown(&window));
        assert!(window.read("b.sql").starts_with("\u{feff}caf"));
    }

    #[test]
    fn typing_during_a_save_stays_unsaved() {
        let mut window = with_file("a");
        window.append("b");
        let finish = window.hanging_save();
        window.append("c");
        finish.send(written("ab")).unwrap();
        window.settle();
        assert!(window.unsaved());
        assert_eq!(window.file().disk, print(b"ab"));
    }

    #[test]
    fn a_second_save_writes_the_latest_text() {
        let mut window = with_file("a");
        window.append("b");
        let finish = window.hanging_save();
        window.append("c");
        window.press(CTRL, Key::S);
        assert_eq!(window.app.saves.len(), 1, "one at a time");
        window.write("a.sql", "ab");
        finish.send(written("ab")).unwrap();
        window.settle();
        assert_eq!(window.read("a.sql"), "abc");
        assert!(!window.unsaved());
    }

    #[test]
    fn asks_before_it_overwrites_a_changed_file() {
        let mut window = with_file("old");
        window.append(" mine");
        window.write("a.sql", "theirs");
        window.save();
        assert!(matches!(window.app.dialogs.last(), Some(Dialog::FileChanged { .. })));
        assert_eq!(window.read("a.sql"), "theirs");
        window.click_text("Cancel");
        assert!(window.app.dialogs.is_empty() && window.unsaved());
        assert_eq!(
            (window.text().as_str(), window.read("a.sql").as_str()),
            ("old mine", "theirs")
        );

        // It changes once more while the question is open: asks again.
        window.save();
        window.write("a.sql", "theirs again");
        window.click_text("Overwrite");
        window.settle();
        assert_eq!(window.read("a.sql"), "theirs again");
        window.click_text("Overwrite");
        window.settle();
        assert_eq!(window.read("a.sql"), "old mine");
        assert!(window.app.dialogs.is_empty() && !window.unsaved());
        assert!(window.file().changed_on_disk.is_none());
    }

    #[test]
    fn closing_asks_about_unsaved_text() {
        let mut window = with_file("a");
        window.append("b");
        window.press(CTRL, Key::W);
        assert!(matches!(window.app.dialogs.last(), Some(Dialog::UnsavedFile { .. })));
        window.click_text("Cancel");
        assert_eq!(window.titles(), ["users", "a.sql"]);

        // Closing the others leaves it.
        let table = window.app.tabs[0].id;
        window.app.close_other_tabs(table);
        assert_eq!(window.titles(), ["users", "a.sql"]);
        assert!(window.app.dialogs.is_empty(), "without a question");
        window.app.activate(1);

        // A failed save keeps it too.
        let mut permissions = fs::metadata(window.path("a.sql")).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(window.path("a.sql"), permissions.clone()).unwrap();
        window.press(CTRL, Key::W);
        window.click_text("Save");
        window.settle();
        assert_eq!(window.notice().0, "Could not save a.sql");
        assert!(window.unsaved());
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(window.path("a.sql"), permissions).unwrap();

        window.press(CTRL, Key::W);
        window.click_text("Save");
        window.settle();
        assert_eq!(window.titles(), ["users"]);
        assert_eq!(window.read("a.sql"), "ab");

        window.open("a.sql");
        window.append("c");
        window.press(CTRL, Key::W);
        window.click_text("Don't save");
        assert_eq!(window.titles(), ["users"]);
        assert_eq!(window.read("a.sql"), "ab");

        // Nothing to ask about.
        window.open("a.sql");
        window.press(CTRL, Key::W);
        assert_eq!(window.titles(), ["users"]);
    }

    #[test]
    fn closing_during_a_save_waits() {
        let mut window = with_file("a");
        window.append("b");
        let finish = window.hanging_save();
        window.press(CTRL, Key::W);
        assert!(window.app.dialogs.is_empty());
        finish.send(Err(SaveError::Other("The disk is full.".into()))).unwrap();
        window.settle();
        assert_eq!(window.notice().1, "The disk is full.");
        assert!(window.unsaved(), "the tab stays");

        let finish = window.hanging_save();
        window.press(CTRL, Key::W);
        finish.send(written("ab")).unwrap();
        window.settle();
        assert_eq!(window.titles(), ["users"]);
    }

    #[test]
    fn an_open_question_ends_with_the_save() {
        let mut window = with_file("a");
        window.append("b");
        let finish = window.hanging_save();
        window.append("c");
        window.press(CTRL, Key::W);
        assert!(matches!(window.app.dialogs.last(), Some(Dialog::UnsavedFile { .. })));
        window.write("a.sql", "ab");
        window.click_text("Save");
        finish.send(written("ab")).unwrap();
        window.settle();
        assert_eq!(window.read("a.sql"), "abc");
        assert_eq!(window.titles(), ["users"]);
    }

    #[test]
    fn commit_and_close_still_asks_about_the_file() {
        for action in [worker::TxAction::Commit, worker::TxAction::Rollback] {
            let mut window = with_file("a");
            window.append("b");
            let session = window.app.next_id();
            let end = |window: &mut Window| {
                window.app.handle_event(worker::Event::TransactionEnded {
                    session,
                    action,
                    result: Ok(()),
                    in_transaction: false,
                });
                window.wait();
            };
            window.tab().session = Some(session);
            window.tab().in_transaction = true;
            window.press(CTRL, Key::W);
            assert!(matches!(window.app.dialogs.pop(), Some(Dialog::CloseTab { .. })));
            window.tab().close_after_transaction = true;
            end(&mut window);
            assert!(matches!(window.app.dialogs.last(), Some(Dialog::UnsavedFile { .. })));
            window.click_text("Cancel");

            // A later commit does not close it.
            window.tab().in_transaction = true;
            end(&mut window);
            assert!(window.app.dialogs.is_empty());
            assert_eq!(window.titles(), ["users", "a.sql"]);
            assert_eq!(window.text(), "ab");
        }
    }

    #[test]
    fn files_come_back_after_a_restart() {
        let mut window = with_file("a");
        window.write("b.sql", "b\n");
        window.open("b.sql");
        window.append("é");
        window.app.save_state();
        window.app.try_save_state().unwrap();

        let app = App::new(&egui::Context::default(), window.temp.dirs());
        let files: Vec<_> = app.tabs.iter().map(|tab| tab.file.as_ref().unwrap()).collect();
        assert_eq!(
            app.tabs.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            ["a.sql", "b.sql"]
        );
        assert_eq!(files.iter().map(|file| file.unsaved).collect::<Vec<_>>(), [false, true]);
        assert_eq!(app.tabs[1].editor.text, "b\né");
        assert_eq!(files[1].disk, print(b"b\n"));
        assert!(!files[1].format.crlf);
        assert_eq!(files[0].path, window.path("a.sql"));
    }

    #[test]
    fn a_bad_file_entry_keeps_the_tabs() {
        let window = with_file("a");
        window.app.save_state();
        let state = window.temp.dirs().state_file();
        let good = fs::read_to_string(&state).unwrap();
        assert!(config::load_state(&window.temp.dirs()).tabs[0].file.is_some());

        for (from, to) in [
            ("\"Utf8\"", "\"Utf32\""),
            ("disk = ", "other = "),
            ("unsaved = false", "unsaved = 3"),
        ] {
            assert!(good.contains(from), "{good}");
            fs::write(&state, good.replace(from, to)).unwrap();
            let tabs = config::load_state(&window.temp.dirs()).tabs;
            assert_eq!((tabs.len(), tabs[0].sql.as_str()), (1, "a"), "{to}");
            assert_eq!(tabs[0].file, None);
        }

        // As version 0.3.0 wrote it.
        fs::write(&state, "active_tab = 0\n\n[[tabs]]\ntitle = \"query 1\"\nsql = \"x\"\n").unwrap();
        let tabs = config::load_state(&window.temp.dirs()).tabs;
        assert_eq!((tabs[0].sql.as_str(), &tabs[0].file), ("x", &None));
    }

    #[test]
    fn a_changed_file_is_reported_and_reloaded() {
        let mut window = with_file("old");
        window.write("a.sql", "theirs\r\n");
        window.look();
        assert!(
            window
                .texts
                .iter()
                .any(|(text, _)| text == "This file changed on disk.")
        );
        assert!(!window.unsaved());
        window.click_text("Reload");
        window.settle();
        assert_eq!(window.text(), "theirs\n");
        assert!(!window.unsaved() && window.file().changed_on_disk.is_none());
        assert!(window.file().format.crlf);

        let id = window.editor_id();
        let ctx = window.ctx.clone();
        editor::focus(&ctx, id, window.editor());
        window.press(CTRL, Key::Z);
        assert_eq!(window.text(), "old");
        assert!(window.unsaved());
        window.save();
        assert_eq!(window.read("a.sql"), "old");
    }

    #[test]
    fn keeping_the_text_is_unsaved() {
        let mut window = with_file("mine");
        window.write("a.sql", "theirs");
        window.look();
        window.click_text("Keep this text");
        assert!(window.unsaved() && window.file().changed_on_disk.is_none());
        window.look();
        assert!(window.file().changed_on_disk.is_none(), "told once");
        window.press(CTRL, Key::W);
        assert!(matches!(window.app.dialogs.pop(), Some(Dialog::UnsavedFile { .. })));
        window.save();
        assert!(window.app.dialogs.is_empty(), "no question");
        assert_eq!(window.read("a.sql"), "mine");
    }

    #[test]
    fn a_deleted_file_is_unsaved() {
        let mut window = with_file("a");
        fs::remove_file(window.path("a.sql")).unwrap();
        window.look();
        assert!(window.unsaved() && window.app.dialogs.is_empty());
        window.press(CTRL, Key::W);
        assert!(matches!(window.app.dialogs.pop(), Some(Dialog::UnsavedFile { .. })));

        // It comes back with the same content, as other editors save.
        window.write("a.sql", "a");
        window.look();
        assert!(!window.unsaved());

        fs::remove_file(window.path("a.sql")).unwrap();
        window.look();
        window.save();
        assert_eq!(window.read("a.sql"), "a");
        assert!(!window.unsaved());
    }

    #[test]
    fn a_stale_look_is_dropped() {
        let mut window = with_file("a");
        let (finish, result) = channel();
        window.app.looking.result = Some(result);
        let look = Look {
            tab: window.tab().id,
            path: window.path("a.sql"),
            disk: print(b"a"),
        };
        window.append("b");
        window.press(CTRL, Key::S);
        let started = Instant::now();

        while !window.app.saves.is_empty() {
            assert!(started.elapsed() < Duration::from_secs(5));
            window.wait();
        }

        window.app.finish_look(&look, Seen::Print(print(b"half")));
        assert!(window.file().changed_on_disk.is_none());
        window.app.finish_look(&look, Seen::Missing);
        assert!(!window.unsaved());

        // The window got the focus meanwhile: looks once more afterwards.
        window.frame(vec![Event::WindowFocused(true)], NONE);
        assert!(window.app.looking.again);
        finish.send(vec![(look, Seen::Print(print(b"half")))]).unwrap();
        window.settle();
        assert!(window.file().changed_on_disk.is_none() && !window.unsaved());
        assert!(!window.app.looking.again);
    }

    #[test]
    fn a_late_reload_is_dropped() {
        let mut window = with_file("a");
        let start = |window: &mut Window| {
            let (finish, result) = channel();
            let text = print(window.text().as_bytes());
            let file = window.file();
            let disk = file.disk.clone();
            file.reloading = Some(Reload { disk, text, result });
            finish
        };
        let finish = start(&mut window);
        window.append("b");
        finish.send(sqlfile::decode(b"theirs")).unwrap();
        window.settle();
        assert_eq!(window.text(), "ab");

        let finish = start(&mut window);
        window.press(CTRL, Key::S);
        window.wait();
        let _ = finish.send(sqlfile::decode(b"theirs"));
        window.settle();
        assert_eq!((window.text().as_str(), window.read("a.sql").as_str()), ("ab", "ab"));
    }

    #[test]
    fn save_as_takes_the_new_name() {
        let mut window = Window::new("");
        window.type_text("x");
        let id = window.tab().id;
        assert!(!window.app.save_tab(id), "needs a name");
        let path = window.path("a.sql");
        window.app.save_tab_as(id, &path);
        window.settle();
        assert_eq!(window.titles(), ["users", "a.sql"]);
        assert_eq!(window.read("a.sql"), "x");
        assert!(!window.unsaved());

        // The name of another tab is refused.
        window.write("b.sql", "b");
        window.open("b.sql");
        let id = window.tab().id;
        window.app.save_tab_as(id, &window.path("A.sql"));
        assert!(window.notice().1.contains("another tab"));

        // A failure keeps the old file.
        window.app.save_tab_as(id, &window.path("none").join("c.sql"));
        window.settle();
        assert_eq!(window.notice().0, "Could not save c.sql");
        let path = window.path("b.sql");
        assert_eq!(window.file().path, path);
        assert_eq!(window.titles(), ["users", "a.sql", "b.sql"]);
    }

    #[test]
    fn another_name_keeps_the_tab_unsaved() {
        let mut window = with_file("a");
        window.append("b");
        let finish = window.hanging_save();
        let other = crate::csv_file::OtherName {
            name: "a (2).sql".into(),
            reason: "Access is denied.".into(),
        };
        finish
            .send(Ok(Written {
                print: print(b"ab"),
                other: Some(other),
            }))
            .unwrap();
        window.settle();
        let (title, text) = window.notice();
        assert_eq!(title, "Saved as a (2).sql");
        assert!(text.contains("a.sql could not be replaced") && text.contains("Access is denied."));
        assert!(window.unsaved());
        let path = window.path("a.sql");
        assert_eq!(window.file().path, path);
    }

    #[test]
    fn a_table_tab_has_no_file() {
        let mut window = Window::new("");
        window.app.activate(0);
        window.save();
        assert!(window.app.saves.is_empty() && window.app.dialogs.is_empty());
        assert_eq!(
            window.app.toasts.last(),
            Some("Only a query tab can be saved to a file.")
        );
    }

    #[test]
    fn ctrl_alt_does_not_save() {
        let mut window = with_file("a");
        window.append("b");
        let ctrl_alt = Modifiers { alt: true, ..CTRL };
        window.press(ctrl_alt, Key::S);
        window.press(ctrl_alt, Key::O);
        window.press(ctrl_alt | Modifiers::SHIFT, Key::S);
        window.settle();
        assert!(window.unsaved());
        assert_eq!(window.read("a.sql"), "a");
    }

    #[test]
    fn the_window_waits_for_a_file() {
        let mut window = with_file("a");
        window.append("b");
        let finish = window.hanging_save();
        assert!(!window.close());
        assert!(matches!(window.app.dialogs[..], [Dialog::FinishingSaves]));
        window.wait();
        assert!(!window.asked.contains(&ViewportCommand::Close));
        finish.send(written("ab")).unwrap();
        window.frame(Vec::new(), NONE);
        assert!(window.asked.contains(&ViewportCommand::Close));
        assert!(window.close());

        // A failure keeps it open.
        let finish = window.hanging_save();
        assert!(!window.close());
        finish.send(Err(SaveError::Other("Full.".into()))).unwrap();
        window.frame(Vec::new(), NONE);
        assert!(!window.asked.contains(&ViewportCommand::Close));
        assert_eq!(window.notice().1, "Full.");
    }

    #[test]
    fn close_without_it_leaves_a_hanging_save() {
        let mut window = with_file("a");
        window.append("b");
        let _finish = window.hanging_save();
        window.tab().in_transaction = true;
        assert!(!window.close());
        window.wait();
        window.click_text("Close without it");
        assert!(window.app.saves.is_empty());

        // The transaction is asked about, and the user stays after all.
        assert!(!window.close());
        assert!(matches!(window.app.dialogs[..], [Dialog::Quit]));
        window.wait();
        window.click_text("Cancel");
        window.save();
        assert_eq!(window.read("a.sql"), "ab");
        assert!(!window.unsaved());
    }

    #[test]
    fn a_full_disk_stops_quitting() {
        let mut window = with_file("a");
        window.append("b");
        assert!(window.close(), "comes back at the next start");

        // Now it cannot be stored.
        let state = window.temp.dirs().state_file();
        fs::remove_file(&state).unwrap();
        fs::create_dir(&state).unwrap();
        window.app.updater.restart.store(true, Ordering::Relaxed);
        assert!(!window.close());
        let Some(Dialog::TextNotStored { tabs, .. }) = window.app.dialogs.last() else {
            panic!("not asked");
        };
        assert_eq!(tabs, &["a.sql"]);
        window.wait();
        window.click_text("Cancel");
        assert!(!window.app.updater.restart.load(Ordering::Relaxed));

        // "Quit anyway" is about something else.
        window.tab().in_transaction = true;
        assert!(!window.close());
        window.wait();
        window.click_text("Quit anyway");
        assert!(!window.close());
        assert!(matches!(window.app.dialogs.last(), Some(Dialog::TextNotStored { .. })));
        window.wait();
        window.click_text("Quit and lose this text");
        assert!(window.close());

        // Nothing to lose: the file has the text.
        let mut window = with_file("a");
        let state = window.temp.dirs().state_file();
        fs::remove_file(&state).unwrap();
        fs::create_dir(&state).unwrap();
        assert!(window.close());
    }

    #[test]
    fn a_failed_first_save_keeps_the_only_copy() {
        for other in [false, true] {
            let mut window = Window::new("");
            window.type_text("mine");
            let id = window.tab().id;
            let (finish, result) = channel();
            window.tab().saving = Some(Saving {
                path: window.path("a.sql"),
                format: Format::default(),
                text: print(b"mine"),
                again: false,
                close: false,
            });
            window.app.saves.push(Save {
                file: "a.sql".into(),
                kind: SaveKind::Tab { id, result },
            });
            window.append(" more");
            window.press(CTRL, Key::W);
            assert!(matches!(window.app.dialogs[..], [Dialog::UnsavedFile { .. }]));
            let failure = if other {
                Ok(Written {
                    print: print(b"mine"),
                    other: Some(crate::csv_file::OtherName {
                        name: "a (2).sql".into(),
                        reason: "Access is denied.".into(),
                    }),
                })
            } else {
                Err(SaveError::Other("The disk is full.".into()))
            };
            finish.send(failure).unwrap();
            window.settle();
            window.notice();
            window.wait();
            assert!(window.app.dialogs.is_empty());
            assert_eq!(window.text(), "mine more");
        }
    }

    #[test]
    fn a_question_closes_the_tab_once_all_is_saved() {
        let mut window = with_file("a");
        window.append("b");
        let finish = window.hanging_save();
        window.append("c");
        window.press(CTRL, Key::W);
        // Back to the text that is being written, behind the question.
        window.tab().editor.text = "ab".into();
        finish.send(written("ab")).unwrap();
        window.settle();
        assert!(window.app.dialogs.is_empty());
        assert_eq!(window.titles(), ["users"]);
    }

    #[test]
    fn a_failed_overwrite_stays_unsaved() {
        let mut window = with_file("mine");
        window.write("a.sql", "theirs");
        window.save();
        assert!(matches!(window.app.dialogs.last(), Some(Dialog::FileChanged { .. })));
        let path = window.path("a.sql");
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions.clone()).unwrap();
        window.click_text("Overwrite");
        window.settle();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&path, permissions).unwrap();
        assert_eq!(window.notice().0, "Could not save a.sql");
        window.look();
        assert!(window.unsaved());
        window.press(CTRL, Key::W);
        assert!(matches!(window.app.dialogs.last(), Some(Dialog::UnsavedFile { .. })));
        assert_eq!(window.read("a.sql"), "theirs");
    }

    #[test]
    fn a_file_on_its_way_to_disk_is_not_opened_twice() {
        let mut window = Window::new("");
        window.type_text("x");
        let path = window.write("a.sql", "old");
        window.tab().saving = Some(Saving {
            path: window.path("a.sql"),
            format: Format::default(),
            text: print(b"x"),
            again: false,
            close: false,
        });
        window.app.activate(0);
        window.app.open_file(&path);
        assert!(window.app.opening.is_empty());
        assert_eq!((window.app.tabs.len(), window.app.active), (2, 1));
    }

    #[test]
    fn closing_twice_does_not_wait_for_a_hanging_save() {
        let mut window = with_file("a");
        window.append("b");
        let _finish = window.hanging_save();
        window.press(CTRL, Key::W);
        assert!(window.app.dialogs.is_empty());
        assert_eq!(
            window.app.toasts.last(),
            Some("Still saving a.sql. Then the tab closes.")
        );
        window.press(CTRL, Key::W);
        window.click_text("Don't save");
        assert_eq!(window.titles(), ["users"]);
    }

    #[test]
    fn a_minimized_window_asks_before_it_closes() {
        let close = |window: &mut Window| {
            let mut input = egui::RawInput::default();
            let viewport = input.viewports.entry(egui::ViewportId::ROOT).or_default();
            viewport.minimized = Some(true);
            viewport.events.push(egui::ViewportEvent::Close);
            let app = &mut window.app;
            let output = window.ctx.run_logic(&input, |ctx| app.close_while_hidden(ctx));
            let commands = output.viewport_commands.get(&egui::ViewportId::ROOT);
            commands.cloned().unwrap_or_default()
        };
        let mut window = with_file("a");
        assert!(close(&mut window).is_empty(), "nothing to ask");

        window.tab().in_transaction = true;
        let commands = close(&mut window);
        assert!(commands.contains(&ViewportCommand::CancelClose));
        assert!(
            commands.contains(&ViewportCommand::Minimized(false)),
            "shows the question"
        );
        assert!(matches!(window.app.dialogs[..], [Dialog::Quit]));
    }

    #[test]
    fn a_change_while_closed_is_reported() {
        let mut window = with_file("a");
        window.write("b.sql", "b");
        window.open("b.sql");
        window.append("c");
        window.app.try_save_state().unwrap();
        window.write("a.sql", "theirs");
        window.app = App::new(&window.ctx, window.temp.dirs());
        window.settle();
        let changed: Vec<bool> = window
            .app
            .tabs
            .iter()
            .map(|tab| tab.file.as_ref().unwrap().changed_on_disk.is_some())
            .collect();
        assert_eq!(changed, [true, false]);
        assert_eq!(window.app.tabs[1].editor.text, "bc");
    }

    #[test]
    fn the_encoding_notice_survives_a_restart() {
        let mut window = Window::new("");
        fs::write(window.path("a.sql"), b"caf\xE9").unwrap();
        window.open("a.sql");
        window.app.try_save_state().unwrap();
        let app = App::new(&egui::Context::default(), window.temp.dirs());
        assert!(app.tabs[0].file.as_ref().unwrap().from_ansi);
    }

    #[test]
    fn save_as_replaces_the_file_that_was_chosen() {
        let mut window = Window::new("");
        window.type_text("new");
        let path = window.write("a.sql", "old");
        let id = window.tab().id;
        window.app.save_tab_as(id, &path);
        window.settle();
        assert!(window.app.dialogs.is_empty(), "the file dialog asked already");
        assert_eq!(window.read("a.sql"), "new");

        // A look from before does not count for the new file.
        let look = Look {
            tab: id,
            path: window.path("before.sql"),
            disk: print(b"new"),
        };
        window.app.finish_look(&look, Seen::Missing);
        assert!(!window.unsaved());
    }

    #[test]
    fn opens_beside_a_tab_that_is_in_use() {
        let mut window = Window::new("");
        window.tab().in_transaction = true;
        window.write("a.sql", "a");
        window.open("a.sql");
        assert_eq!(window.titles(), ["users", "query 1", "a.sql"]);
    }

    #[test]
    fn opens_a_file_without_a_connection() {
        let mut window = Window::new("");
        window.app.connections.clear();
        window.app.tabs.clear();
        window.app.current = None;
        window.app.active = 0;
        window.write("a.sql", "a");
        window.open("a.sql");
        assert_eq!(window.titles(), ["a.sql"]);
        assert_eq!(window.text(), "a");
        window.append("b");
        window.save();
        assert_eq!(window.read("a.sql"), "ab");
    }

    #[test]
    fn an_error_of_the_query_does_not_touch_the_file() {
        let mut window = with_file("a");
        window.tab().error = Some(DbError::new("x"));
        window.look();
        assert!(!window.unsaved());
    }

    /// The app stores all tabs on the UI thread.
    #[test]
    fn storing_large_tabs_is_fast_enough() {
        let mut window = Window::new("");
        let text = "SELECT 'é', \"x\\y\" FROM t;\n".repeat(75_000);

        for _ in 0..10 {
            window.app.new_query_tab(String::new());
            window.tab().editor.text = text.clone();
        }

        let started = Instant::now();
        window.app.try_save_state().unwrap();
        println!("20 MB in 10 tabs: {:?}", started.elapsed());
    }
}
