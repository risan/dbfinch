//! Writes CSV files so that a failure never damages the file that is there.
//!
//! The data goes to a new file next to the target, which takes the target's
//! place once it is complete and on the disk.

use std::borrow::Cow;
use std::fs;
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, GENERIC_WRITE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW};
use windows::Win32::Security::{
    ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl, INHERITED_ACE,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
    UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows::Win32::Storage::FileSystem::{DELETE, MOVE_FILE_FLAGS, MoveFileExW};
use windows::core::HSTRING;

use crate::export::{FILE_MARK, push_cell};
use crate::result::push_hex;

#[derive(Default)]
struct InUse {
    /// Lowercase paths of the files that are being replaced.
    files: Vec<String>,
    writers: usize,
}

static IN_USE: Mutex<InUse> = Mutex::new(InUse {
    files: Vec::new(),
    writers: 0,
});
static FREED: Condvar = Condvar::new();

/// Keeps a second writer away from the same file.
struct Claim(String);

impl Claim {
    fn new(target: &Path) -> io::Result<Self> {
        // Windows treats names that differ only in case as the same file.
        let key = target.to_string_lossy().to_lowercase();
        let mut in_use = IN_USE.lock().unwrap();

        if in_use.files.contains(&key) {
            return Err(io::Error::other("DBFinch is already writing this file."));
        }

        in_use.files.push(key.clone());
        Ok(Self(key))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        IN_USE.lock().unwrap().files.retain(|key| *key != self.0);
    }
}

/// Counts a thread that may still have a file to finish or to delete.
pub(crate) struct Writer;

impl Writer {
    pub(crate) fn new() -> Self {
        IN_USE.lock().unwrap().writers += 1;
        Self
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        IN_USE.lock().unwrap().writers -= 1;
        FREED.notify_all();
    }
}

/// Waits for files that are still being written, before the program ends.
pub fn wait_for_writers(limit: Duration) {
    let in_use = IN_USE.lock().unwrap();
    let _ = FREED.wait_timeout_while(in_use, limit, |in_use| in_use.writers > 0);
}

/// The file system calls that can fail, so that tests can make them fail.
#[doc(hidden)]
pub trait Disk {
    fn write(&self, file: &mut fs::File, bytes: &[u8]) -> io::Result<()> {
        file.write_all(bytes)
    }

    fn sync(&self, file: &fs::File) -> io::Result<()> {
        file.sync_all()
    }

    fn rename(&self, from: &Path, to: &Path, replace: bool) -> io::Result<()> {
        if replace {
            fs::rename(from, to)
        } else {
            rename_to_new(from, to)
        }
    }
}

pub(crate) struct RealDisk;

impl Disk for RealDisk {}

impl<D: Disk> Disk for &D {
    fn write(&self, file: &mut fs::File, bytes: &[u8]) -> io::Result<()> {
        (*self).write(file, bytes)
    }

    fn sync(&self, file: &fs::File) -> io::Result<()> {
        (*self).sync(file)
    }

    fn rename(&self, from: &Path, to: &Path, replace: bool) -> io::Result<()> {
        (*self).rename(from, to, replace)
    }
}

/// An unfinished file. Dropping it deletes what was written.
struct PartFile<D: Disk> {
    disk: D,
    file: Option<fs::File>,
    part: PathBuf,
    target: PathBuf,
    /// Whether there was a file to replace when the work began.
    replace: bool,
    _claim: Claim,
}

impl<D: Disk> PartFile<D> {
    fn create(target: &Path, disk: D) -> io::Result<Self> {
        let target = resolve(target);
        let claim = Claim::new(&target)?;

        // Fails now, not after all the work, if the file is read-only or open
        // in a program such as Excel. A rename needs the right to delete it.
        let replace = match fs::OpenOptions::new()
            .access_mode(GENERIC_WRITE.0 | DELETE.0)
            .open(&target)
        {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        let (part, file) = create_part(&target).map_err(|error| match error.kind() {
            io::ErrorKind::PermissionDenied => io::Error::other(format!(
                "DBFinch may not create files in this folder, so it cannot replace the file safely. {error}"
            )),
            _ => error,
        })?;
        let part = Self {
            disk,
            file: Some(file),
            part,
            target,
            replace,
            _claim: claim,
        };

        // Before any row is in it.
        if replace {
            copy_permissions(&part.target, &part.part)?;
        }

        Ok(part)
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let file = self.file.as_mut().expect("open until it is complete");
        self.disk.write(file, bytes)
    }

    /// Makes sure that all of it is on the disk.
    fn complete(&mut self) -> io::Result<()> {
        let file = self.file.take().expect("open until it is complete");
        self.disk.sync(&file)
        // Closed here: Windows does not rename an open file.
    }

    /// Puts the complete file in its place.
    fn publish(self) -> io::Result<Option<OtherName>> {
        debug_assert!(self.file.is_none());

        let Err(reason) = self.disk.rename(&self.part, &self.target, self.replace) else {
            return Ok(None);
        };

        // Someone opened the old file in the meantime, or made one. The new
        // file is complete, so keep it under another name.
        for path in other_names(&self.target) {
            match self.disk.rename(&self.part, &path, false) {
                Ok(()) => {
                    return Ok(Some(OtherName {
                        name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                        reason: reason.to_string(),
                    }));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => break,
            }
        }

        Err(reason)
    }
}

impl<D: Disk> Drop for PartFile<D> {
    fn drop(&mut self) {
        // Windows does not delete an open file.
        self.file = None;
        // After a rename there is nothing left to delete.
        let _ = fs::remove_file(&self.part);
    }
}

/// The file itself if `target` is a link to it, and one spelling for its folder.
fn resolve(target: &Path) -> PathBuf {
    if let Ok(path) = fs::canonicalize(target) {
        return path;
    }

    match (target.parent().map(fs::canonicalize), target.file_name()) {
        (Some(Ok(folder)), Some(name)) => folder.join(name),
        _ => target.to_owned(),
    }
}

fn create_part(target: &Path) -> io::Result<(PathBuf, fs::File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);

    loop {
        let mut name = target.file_name().unwrap_or_default().to_owned();
        name.push(format!(
            ".{}-{}.part",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let part = target.with_file_name(name);

        match fs::OpenOptions::new().write(true).create_new(true).open(&part) {
            Ok(file) => return Ok((part, file)),
            // Left behind by a crash.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
}

/// `people (2).csv`, `people (3).csv` and so on for `people.csv`.
fn other_names(target: &Path) -> impl Iterator<Item = PathBuf> {
    let stem = target.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ending = target
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (2..100).map(move |n| target.with_file_name(format!("{stem} ({n}){ending}")))
}

/// `fs::rename` replaces a file that is there. This one fails.
fn rename_to_new(from: &Path, to: &Path) -> io::Result<()> {
    unsafe { MoveFileExW(&HSTRING::from(from), &HSTRING::from(to), MOVE_FILE_FLAGS(0)) }
        .map_err(|_| io::Error::last_os_error())
}

/// Gives `to` the access rights that were set on `from` itself. The rights that
/// come from the folder are the same for both already.
fn copy_permissions(from: &Path, to: &Path) -> io::Result<()> {
    struct Descriptor(PSECURITY_DESCRIPTOR);

    impl Drop for Descriptor {
        fn drop(&mut self) {
            unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
        }
    }

    let mut descriptor = Descriptor(PSECURITY_DESCRIPTOR::default());
    let mut list: *mut ACL = std::ptr::null_mut();
    let read = unsafe {
        GetNamedSecurityInfoW(
            &HSTRING::from(from),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut list),
            None,
            &mut descriptor.0,
        )
    };

    if read == ERROR_ACCESS_DENIED {
        return Err(io::Error::other("Could not read the permissions of the old file."));
    }

    // Some drives have no permissions.
    if read.is_err() || list.is_null() {
        return Ok(());
    }

    let mut control = 0;
    let mut revision = 0;
    unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) }.map_err(io::Error::other)?;
    let protected = control & SE_DACL_PROTECTED.0 != 0;
    // Valid for as long as the descriptor.
    let count = u32::from(unsafe { (*list).AceCount });
    let own = (0..count).any(|index| {
        let mut entry = std::ptr::null_mut();
        unsafe {
            GetAce(list, index, &mut entry).is_ok()
                && u32::from((*entry.cast::<ACE_HEADER>()).AceFlags) & INHERITED_ACE.0 == 0
        }
    });

    if !protected && !own {
        return Ok(());
    }

    let inheritance = if protected {
        PROTECTED_DACL_SECURITY_INFORMATION
    } else {
        UNPROTECTED_DACL_SECURITY_INFORMATION
    };
    let set = unsafe {
        SetNamedSecurityInfoW(
            &HSTRING::from(to),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | inheritance,
            None,
            None,
            Some(list),
            None,
        )
    };
    set.ok()
        .map_err(|error| io::Error::other(format!("Could not keep the permissions of the old file: {error}")))
}

/// The new file is complete, but could not get the chosen name.
#[derive(Debug, PartialEq, Eq)]
pub struct OtherName {
    pub name: String,
    pub reason: String,
}

pub type Saved = Result<Option<OtherName>, String>;

/// Writes `text` to `target` on its own thread, so a slow disk or network drive
/// does not hold up the window. `notify` runs when the result can be received.
pub fn save(target: PathBuf, text: String, notify: impl FnOnce() + Send + 'static) -> Receiver<Saved> {
    let (sender, receiver) = channel();
    // Counted here, so that a window that closes right away still waits for it.
    let writer = Writer::new();

    std::thread::spawn(move || {
        let _writer = writer;
        let saved = replace(&target, text.as_bytes(), RealDisk, |_| Ok(()));
        let _ = sender.send(saved.map_err(|e| e.to_string()));
        notify();
    });
    receiver
}

/// Writes a whole file. `check` gets the file that will be replaced, when the
/// new one is complete, and can still stop it.
pub(crate) fn replace(
    target: &Path,
    bytes: &[u8],
    disk: impl Disk,
    check: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<Option<OtherName>> {
    let mut part = PartFile::create(target, disk)?;
    part.write(bytes)?;
    part.complete()?;
    check(&part.target)?;
    part.publish()
}

/// A chunk goes to the writer when it has this many bytes.
const CHUNK: usize = 1024 * 1024;
/// How many bytes may wait for the disk. A larger chunk waits alone.
const ROOM: usize = 8 * CHUNK;
/// How long to wait for a disk that does not answer after a cancel.
const DISK_TIMEOUT: Duration = Duration::from_secs(2);
const REPORT_EVERY: Duration = Duration::from_millis(250);

enum Message {
    /// The permit frees its room when the bytes are written.
    Chunk(String, OwnedSemaphorePermit),
    Publish,
}

/// Reading must stop: the user cancelled, or the file has failed
/// (`CsvOut::failure`).
#[derive(Debug)]
pub struct Stopped;

#[derive(Debug, PartialEq, Eq)]
pub enum CsvError {
    Cancelled,
    Failed(String),
}

/// How the writer ended.
type Ended = Result<Option<OtherName>, CsvError>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub rows: u64,
    pub bytes: u64,
    /// The file has failed, and the rest is only read to keep a transaction.
    pub draining: bool,
}

/// A value for the file. Bytes become hex right in the buffer, because they can
/// be large.
pub enum Cell<'a> {
    Text(Cow<'a, str>),
    Bytes(&'a [u8]),
    /// Bytes that already are hex digits.
    Hex(&'a str),
}

impl<'a> From<&'a str> for Cell<'a> {
    fn from(text: &'a str) -> Self {
        Cell::Text(Cow::Borrowed(text))
    }
}

/// A CSV file that is written while its rows arrive. A thread does the disk
/// work, so that a slow disk holds up this query and nothing else. The file
/// appears only after `publish`.
pub struct CsvOut {
    sender: Option<Sender<Message>>,
    room: Arc<Semaphore>,
    /// How the writer ended. None once that is known.
    outcome: Option<oneshot::Receiver<Ended>>,
    /// Set once a cancel can no longer stop the file from appearing.
    placing: Arc<AtomicBool>,
    /// Ends the writer without the chunks that still wait for it.
    abandon: Option<DropGuard>,
    buffer: String,
    columns: Vec<String>,
    progress: Progress,
    report: Box<dyn FnMut(Progress) + Send>,
    reported: Instant,
    failure: Option<String>,
}

impl CsvOut {
    /// Creates the unfinished file. `report` gets the progress a few times a
    /// second.
    pub async fn open(
        target: PathBuf,
        cancel: &CancellationToken,
        report: impl FnMut(Progress) + Send + 'static,
    ) -> Result<Self, CsvError> {
        Self::open_on(target, RealDisk, cancel, report).await
    }

    #[doc(hidden)]
    pub async fn open_on(
        target: PathBuf,
        disk: impl Disk + Send + 'static,
        cancel: &CancellationToken,
        report: impl FnMut(Progress) + Send + 'static,
    ) -> Result<Self, CsvError> {
        let (sender, messages) = channel();
        let (ready, created) = oneshot::channel();
        let (ended, outcome) = oneshot::channel();
        let room = Arc::new(Semaphore::new(ROOM));
        let placing = Arc::new(AtomicBool::new(false));
        let stop = cancel.child_token();
        let abandon = stop.clone().drop_guard();
        let work = WriterThread {
            messages,
            stop,
            placing: placing.clone(),
        };
        let writer = Writer::new();
        let thread_room = room.clone();

        std::thread::spawn(move || {
            let _writer = writer;
            let saved = match PartFile::create(&target, disk) {
                Ok(part) => {
                    let _ = ready.send(Ok(()));
                    work.run(part)
                }
                Err(error) => {
                    let _ = ready.send(Err(error.to_string()));
                    return;
                }
            };
            let _ = ended.send(saved);
            // Wakes a reader that waits for room.
            thread_room.close();
        });

        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CsvError::Cancelled),
            created = created => match created {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Err(CsvError::Failed(error)),
                Err(_) => return Err(CsvError::Failed(NO_ANSWER.into())),
            },
        }

        Ok(Self {
            sender: Some(sender),
            room,
            outcome: Some(outcome),
            placing,
            abandon: Some(abandon),
            buffer: String::new(),
            columns: Vec::new(),
            progress: Progress::default(),
            report: Box::new(report),
            reported: Instant::now(),
            failure: None,
        })
    }

    /// Writes the header.
    pub fn start(&mut self, columns: impl IntoIterator<Item = impl Into<String>>) {
        self.columns = columns.into_iter().map(Into::into).collect();
        self.buffer.push(FILE_MARK);

        for (index, name) in self.columns.iter().enumerate() {
            if index > 0 {
                self.buffer.push(',');
            }

            push_cell(&mut self.buffer, name, ',');
        }

        self.buffer.push_str("\r\n");
    }

    pub fn started(&self) -> bool {
        !self.columns.is_empty()
    }

    /// Writes one row. `cell` gives the value of a column, or why it has none.
    pub async fn row<'a>(
        &mut self,
        cancel: &CancellationToken,
        cell: impl Fn(usize) -> Result<Option<Cell<'a>>, String>,
    ) -> Result<(), Stopped> {
        for index in 0..self.columns.len() {
            if index > 0 {
                self.buffer.push(',');
            }

            let before = self.buffer.len();

            match cell(index) {
                Ok(None) => {}
                Ok(Some(Cell::Text(text))) => push_cell(&mut self.buffer, &text, ','),
                Ok(Some(Cell::Bytes(bytes))) => push_hex(&mut self.buffer, bytes),
                Ok(Some(Cell::Hex(digits))) => {
                    self.buffer.push_str("0x");
                    self.buffer.push_str(digits);
                    self.buffer[before + 2..].make_ascii_uppercase();
                }
                Err(reason) => {
                    self.failure = Some(format!(
                        "Row {}, column \"{}\": {reason}",
                        self.progress.rows + 1,
                        self.columns[index]
                    ));
                    return Err(Stopped);
                }
            }

            if self.buffer.len() - before > CHUNK {
                // Let the other sessions run between large values.
                tokio::task::yield_now().await;
            }
        }

        self.buffer.push_str("\r\n");
        self.progress.rows += 1;

        if self.reported.elapsed() >= REPORT_EVERY {
            self.report();
        }

        if self.buffer.len() >= CHUNK {
            self.deliver(cancel).await?;
        }

        Ok(())
    }

    fn report(&mut self) {
        self.reported = Instant::now();
        let mut progress = self.progress;
        progress.bytes += self.buffer.len() as u64;
        (self.report)(progress);
    }

    /// Whether to read the rest without writing it, now that `row` has stopped.
    /// Stopping a query can cost the open transaction, and a file that failed
    /// is no reason for that. A cancel is.
    pub fn read_on(&mut self, in_transaction: bool) -> bool {
        let read_on = in_transaction && self.failure.is_some();

        if read_on {
            self.progress.draining = true;
            self.report();
        }

        read_on
    }

    /// Hands the buffer to the writer, and waits while too much is waiting.
    async fn deliver(&mut self, cancel: &CancellationToken) -> Result<(), Stopped> {
        if self.buffer.is_empty() {
            return Ok(());
        }

        let size = self.buffer.len().min(ROOM) as u32;
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Stopped),
            permit = self.room.clone().acquire_many_owned(size) => permit,
        };
        let sent = match (permit, &self.sender) {
            (Ok(permit), Some(sender)) => {
                self.progress.bytes += self.buffer.len() as u64;
                sender
                    .send(Message::Chunk(std::mem::take(&mut self.buffer), permit))
                    .is_ok()
            }
            _ => false,
        };

        if !sent {
            if let Some(outcome) = &mut self.outcome {
                let ended = outcome.await;
                self.note_end(ended);
            }

            return Err(Stopped);
        }

        // A fast query must not keep the other sessions waiting.
        tokio::task::yield_now().await;
        Ok(())
    }

    /// Waits until the file fails, which can happen long before the next row
    /// arrives. Afterwards `failure` says why, and `read_on` what to do.
    pub async fn writer_failed(&mut self) {
        match &mut self.outcome {
            Some(outcome) if self.failure.is_none() => {
                let ended = outcome.await;
                self.note_end(ended);
            }
            _ => std::future::pending().await,
        }
    }

    /// The writer ended before the file was complete.
    fn note_end(&mut self, ended: Result<Ended, oneshot::error::RecvError>) {
        self.outcome = None;
        let reason = match ended {
            Ok(Err(CsvError::Cancelled)) => return,
            Ok(Err(CsvError::Failed(reason))) => reason,
            Ok(Ok(_)) | Err(_) => NO_ANSWER.to_owned(),
        };
        self.failure.get_or_insert(reason);
    }

    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// Records why the file cannot be complete.
    pub fn fail(&mut self, reason: impl Into<String>) -> Stopped {
        self.failure.get_or_insert(reason.into());
        Stopped
    }

    /// Puts the file in its place, once every row is in it.
    pub async fn publish(mut self, cancel: &CancellationToken) -> Result<(Progress, Option<OtherName>), CsvError> {
        if self.deliver(cancel).await.is_err() {
            return Err(self.discard().await);
        }

        let (Some(sender), Some(mut outcome)) = (self.sender.take(), self.outcome.take()) else {
            return Err(self.discard().await);
        };
        let _ = sender.send(Message::Publish);

        let saved = tokio::select! {
            biased;
            saved = &mut outcome => saved,
            _ = cancel.cancelled() => {
                match tokio::time::timeout(DISK_TIMEOUT, &mut outcome).await {
                    Ok(saved) => saved,
                    // Whether it appears is only known once the rename is over.
                    Err(_) if self.placing.load(Ordering::SeqCst) => outcome.await,
                    Err(_) => return Err(CsvError::Failed(NO_ANSWER.into())),
                }
            }
        };

        match saved {
            Ok(Ok(other)) => Ok((self.progress, other)),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(CsvError::Failed(NO_ANSWER.into())),
        }
    }

    /// Deletes the unfinished file. Returns why there is no file.
    pub async fn discard(mut self) -> CsvError {
        self.sender = None;
        self.abandon = None;

        if let Some(outcome) = self.outcome.take() {
            match tokio::time::timeout(DISK_TIMEOUT, outcome).await {
                // It may have failed after the last look.
                Ok(ended) => self.note_end(ended),
                Err(_) => {
                    self.failure.get_or_insert(NO_ANSWER.into());
                }
            }
        }

        match self.failure {
            Some(failure) => CsvError::Failed(failure),
            None => CsvError::Cancelled,
        }
    }
}

const NO_ANSWER: &str = "The disk does not answer, so an unfinished .part file may be left next to the chosen file.";

struct WriterThread {
    messages: Receiver<Message>,
    stop: CancellationToken,
    placing: Arc<AtomicBool>,
}

impl WriterThread {
    /// Returning drops `part`, which deletes a file that was not published.
    fn run(self, mut part: PartFile<impl Disk>) -> Ended {
        let failed = |error: io::Error| CsvError::Failed(error.to_string());

        while let Ok(message) = self.messages.recv() {
            if self.stop.is_cancelled() {
                break;
            }

            match message {
                Message::Chunk(text, _permit) => part.write(text.as_bytes()).map_err(failed)?,
                Message::Publish => {
                    part.complete().map_err(failed)?;
                    self.placing.store(true, Ordering::SeqCst);

                    if self.stop.is_cancelled() {
                        break;
                    }

                    return part.publish().map_err(failed);
                }
            }
        }

        Err(CsvError::Cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TestDir;
    use std::cell::Cell as Counter;

    struct Folder(PathBuf, #[allow(dead_code)] TestDir);

    impl Folder {
        fn new() -> Self {
            let dir = TestDir::new();
            Self(dir.dirs().root, dir)
        }

        fn target(&self) -> PathBuf {
            self.0.join("people.csv")
        }

        fn files(&self) -> Vec<(String, String)> {
            let mut files: Vec<_> = fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .map(|path| {
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    (name, fs::read_to_string(path).unwrap())
                })
                .collect();
            files.sort();
            files
        }

        /// Does not read the files, which may be deleted meanwhile.
        fn is_empty(&self) -> bool {
            fs::read_dir(&self.0).unwrap().next().is_none()
        }

        /// Asserts what is in the folder: name, text, name, text.
        fn holds(&self, expected: &[(&str, &str)]) {
            let files = self.files();
            let files: Vec<_> = files.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect();
            assert_eq!(files, expected);
        }
    }

    #[derive(Default)]
    struct BadDisk {
        write: bool,
        sync: bool,
        renames_to_refuse: Counter<usize>,
    }

    fn full() -> io::Error {
        io::Error::from(io::ErrorKind::StorageFull)
    }

    impl Disk for BadDisk {
        fn write(&self, file: &mut fs::File, bytes: &[u8]) -> io::Result<()> {
            // A full disk takes a part of the data first.
            file.write_all(&bytes[..bytes.len() / 2])?;
            if self.write {
                return Err(full());
            }
            file.write_all(&bytes[bytes.len() / 2..])
        }

        fn sync(&self, file: &fs::File) -> io::Result<()> {
            if self.sync { Err(full()) } else { file.sync_all() }
        }

        fn rename(&self, from: &Path, to: &Path, replace: bool) -> io::Result<()> {
            match self.renames_to_refuse.get() {
                0 => RealDisk.rename(from, to, replace),
                n => {
                    self.renames_to_refuse.set(n - 1);
                    Err(io::ErrorKind::PermissionDenied.into())
                }
            }
        }
    }

    fn write_with(disk: &BadDisk, target: &Path) -> io::Result<Option<OtherName>> {
        let mut part = PartFile::create(target, disk)?;
        part.write(b"new")?;
        part.complete()?;
        part.publish()
    }

    #[test]
    fn replaces_the_file_only_when_complete() {
        let folder = Folder::new();
        fs::write(folder.target(), "old").unwrap();
        let mut part = PartFile::create(&folder.target(), RealDisk).unwrap();
        part.write(b"new ").unwrap();
        assert_eq!(fs::read_to_string(folder.target()).unwrap(), "old");
        part.write(b"rows").unwrap();
        part.complete().unwrap();
        part.publish().unwrap();
        folder.holds(&[("people.csv", "new rows")]);
    }

    #[test]
    fn a_failure_leaves_the_old_file_and_nothing_else() {
        let folder = Folder::new();
        let bad_disks = [
            BadDisk {
                write: true,
                ..Default::default()
            },
            BadDisk {
                sync: true,
                ..Default::default()
            },
            BadDisk {
                renames_to_refuse: Counter::new(2),
                ..Default::default()
            },
        ];

        for disk in &bad_disks {
            write_with(disk, &folder.target()).unwrap_err();
            folder.holds(&[]);
        }

        fs::write(folder.target(), "old").unwrap();

        for disk in &bad_disks {
            disk.renames_to_refuse.set(if disk.write || disk.sync { 0 } else { 2 });
            write_with(disk, &folder.target()).unwrap_err();
            folder.holds(&[("people.csv", "old")]);
        }

        // Given up half way.
        let mut part = PartFile::create(&folder.target(), RealDisk).unwrap();
        part.write(b"new").unwrap();
        drop(part);
        folder.holds(&[("people.csv", "old")]);
    }

    #[test]
    fn a_file_that_got_locked_meanwhile_does_not_lose_the_new_rows() {
        let folder = Folder::new();
        fs::write(folder.target(), "old").unwrap();
        fs::write(folder.0.join("people (2).csv"), "other").unwrap();
        let disk = BadDisk {
            renames_to_refuse: Counter::new(1),
            ..Default::default()
        };
        let other = write_with(&disk, &folder.target()).unwrap();
        assert_eq!(other.unwrap().name, "people (3).csv");
        folder.holds(&[
            ("people (2).csv", "other"),
            ("people (3).csv", "new"),
            ("people.csv", "old"),
        ]);
    }

    #[test]
    fn a_file_open_elsewhere_fails_before_any_work() {
        let folder = Folder::new();
        fs::write(folder.target(), "old").unwrap();
        // Excel lets others read, but not write.
        let excel = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(folder.target())
            .unwrap();
        assert!(PartFile::create(&folder.target(), RealDisk).is_err());
        drop(excel);
        // Lets others write, but not replace the file.
        let viewer = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(folder.target())
            .unwrap();
        assert!(PartFile::create(&folder.target(), RealDisk).is_err());
        drop(viewer);
        folder.holds(&[("people.csv", "old")]);
        assert!(PartFile::create(&folder.target(), RealDisk).is_ok());
        assert!(PartFile::create(&folder.0.join("missing").join("a.csv"), RealDisk).is_err());
    }

    #[test]
    fn a_file_that_appeared_meanwhile_is_not_overwritten() {
        let folder = Folder::new();
        let mut part = PartFile::create(&folder.target(), RealDisk).unwrap();
        part.write(b"new").unwrap();
        fs::write(folder.target(), "other").unwrap();
        part.complete().unwrap();
        assert_eq!(part.publish().unwrap().unwrap().name, "people (2).csv");
        folder.holds(&[("people (2).csv", "new"), ("people.csv", "other")]);
    }

    #[test]
    fn keeps_the_permissions_of_the_file_it_replaces() {
        let icacls = |path: &Path, change: &[&str]| {
            let output = std::process::Command::new("icacls")
                .arg(path)
                .args(change)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout)
                .replace(&*path.to_string_lossy(), "")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let user = std::env::var("USERNAME").unwrap();
        let only_me = format!("{user}:F");

        let everyone = "*S-1-1-0:R";

        // On top of the folder's rights, and without them.
        for change in [
            vec!["/grant", everyone],
            vec!["/inheritance:r", "/grant:r", &only_me, everyone],
        ] {
            let folder = Folder::new();
            fs::write(folder.target(), "old").unwrap();
            let from_the_folder = icacls(&folder.target(), &[]);
            icacls(&folder.target(), &change);
            let set = icacls(&folder.target(), &[]);
            assert_ne!(set, from_the_folder);

            let mut part = PartFile::create(&folder.target(), RealDisk).unwrap();
            // Also while it is being written.
            let plain = part.part.to_string_lossy().replace(r"\\?\", "");
            assert_eq!(icacls(Path::new(&plain), &[]), set);
            part.write(b"new").unwrap();
            part.complete().unwrap();
            part.publish().unwrap();
            assert_eq!(icacls(&folder.target(), &[]), set);
            folder.holds(&[("people.csv", "new")]);
        }
    }

    #[test]
    fn one_writer_for_each_file() {
        let folder = Folder::new();
        let first = PartFile::create(&folder.target(), RealDisk).unwrap();
        let same_file = folder.0.join(".").join("PEOPLE.csv");
        assert!(PartFile::create(&same_file, RealDisk).is_err());
        assert!(PartFile::create(&folder.0.join("orders.csv"), RealDisk).is_ok());
        drop(first);
        assert!(PartFile::create(&same_file, RealDisk).is_ok());
        folder.holds(&[]);
    }

    #[test]
    fn saves_on_another_thread() {
        let folder = Folder::new();
        let (notified, wait) = channel();
        let saved = save(folder.target(), "id\r\n1\r\n".into(), move || {
            notified.send(()).unwrap();
        });
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(saved.try_recv().unwrap(), Ok(None));
        folder.holds(&[("people.csv", "id\r\n1\r\n")]);

        let saved = save(folder.0.join("missing").join("a.csv"), String::new(), || {});
        assert!(saved.recv_timeout(Duration::from_secs(5)).unwrap().is_err());
    }

    /// A disk that can be made to stop, or to fail at a call.
    #[derive(Clone, Default)]
    struct SlowDisk {
        stalled: Arc<AtomicBool>,
        full: Arc<AtomicBool>,
        written: Arc<AtomicU64>,
        /// Stops in the rename instead of in the writes.
        stall_rename: bool,
    }

    impl SlowDisk {
        fn wait(&self) {
            while self.stalled.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    impl Disk for SlowDisk {
        fn write(&self, file: &mut fs::File, bytes: &[u8]) -> io::Result<()> {
            if !self.stall_rename {
                self.wait();
            }
            if self.full.load(Ordering::SeqCst) {
                return Err(full());
            }
            self.written.fetch_add(1, Ordering::SeqCst);
            file.write_all(bytes)
        }

        fn rename(&self, from: &Path, to: &Path, replace: bool) -> io::Result<()> {
            if self.stall_rename {
                self.wait();
            }
            RealDisk.rename(from, to, replace)
        }
    }

    fn run<T>(work: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(work)
    }

    async fn open(folder: &Folder, disk: &SlowDisk, cancel: &CancellationToken) -> CsvOut {
        let mut out = CsvOut::open_on(folder.target(), disk.clone(), cancel, |_| {})
            .await
            .unwrap();
        out.start(["id", "text"]);
        out
    }

    async fn add(out: &mut CsvOut, cancel: &CancellationToken, text: &str) -> Result<(), Stopped> {
        out.row(cancel, |i| Ok(Some(if i == 0 { "1" } else { text }.into())))
            .await
    }

    #[test]
    fn streams_the_same_file_as_a_save() {
        let folder = Folder::new();
        run(async {
            let cancel = CancellationToken::new();
            let (sent, reports) = channel();
            let mut out = CsvOut::open(folder.target(), &cancel, move |p| sent.send(p).unwrap())
                .await
                .unwrap();
            out.start(["a,b", "c"]);
            let rows = [[Some("say \"hi\""), None], [Some(""), Some("日本\r\n")]];

            for row in rows {
                out.row(&cancel, |i| Ok(row[i].map(Cell::from))).await.unwrap();
            }

            // More than fits in the room at once.
            let large = "x".repeat(CHUNK + 1);
            for _ in 0..12 {
                out.row(&cancel, |_| Ok(Some(large.as_str().into()))).await.unwrap();
            }

            folder
                .0
                .join("people.csv")
                .try_exists()
                .unwrap()
                .then(|| panic!("too early"));
            std::thread::sleep(REPORT_EVERY);
            out.row(&cancel, |_| Ok(None)).await.unwrap();
            let (done, other) = out.publish(&cancel).await.unwrap();
            assert_eq!((done.rows, other), (15, None));

            let text = fs::read_to_string(folder.target()).unwrap();
            assert_eq!(text.len() as u64, done.bytes);
            assert!(text.starts_with("\u{feff}\"a,b\",c\r\n\"say \"\"hi\"\"\",\r\n,\"日本\r\n\"\r\nxxx"));
            assert!(text.ends_with("xxx\r\n,\r\n"));
            assert_eq!(reports.try_iter().last().unwrap().rows, 15);
        });
        assert_eq!(folder.files().len(), 1);
    }

    #[test]
    fn a_stalled_disk_holds_up_only_its_own_query() {
        let folder = Folder::new();
        let disk = SlowDisk::default();
        run(async {
            let cancel = CancellationToken::new();
            let mut out = open(&folder, &disk, &cancel).await;
            disk.stalled.store(true, Ordering::SeqCst);
            let large = "x".repeat(CHUNK);
            let mut accepted = 0;
            let filling = async {
                while add(&mut out, &cancel, &large).await.is_ok() {
                    accepted += 1;
                }
            };
            let others = async {
                // Runs although the writer is stuck, and stops the wait.
                tokio::time::sleep(Duration::from_millis(100)).await;
                cancel.cancel();
            };
            let started = Instant::now();
            tokio::join!(filling, others);
            assert!(started.elapsed() < Duration::from_secs(1));
            assert!((6..=8).contains(&accepted), "{accepted}");
            assert_eq!(out.failure(), None);
            disk.stalled.store(false, Ordering::SeqCst);
            assert_eq!(out.discard().await, CsvError::Cancelled);
        });
        folder.holds(&[]);
    }

    #[test]
    fn a_full_disk_stops_the_rows() {
        let folder = Folder::new();
        fs::write(folder.target(), "old").unwrap();
        let disk = SlowDisk::default();
        disk.full.store(true, Ordering::SeqCst);
        run(async {
            let cancel = CancellationToken::new();
            let mut out = open(&folder, &disk, &cancel).await;
            let large = "x".repeat(CHUNK);
            while add(&mut out, &cancel, &large).await.is_ok() {}
            let failure = out.failure().unwrap().to_owned();
            assert_eq!(out.discard().await, CsvError::Failed(failure));

            // Noticed only at the end.
            let mut out = open(&folder, &disk, &cancel).await;
            add(&mut out, &cancel, "small").await.unwrap();
            assert!(matches!(out.publish(&cancel).await, Err(CsvError::Failed(_))));
        });
        folder.holds(&[("people.csv", "old")]);
    }

    #[test]
    fn a_full_disk_is_noticed_without_another_row() {
        let folder = Folder::new();
        let disk = SlowDisk::default();
        disk.full.store(true, Ordering::SeqCst);
        run(async {
            let cancel = CancellationToken::new();
            let large = "x".repeat(CHUNK);

            for in_transaction in [false, true] {
                let mut out = open(&folder, &disk, &cancel).await;
                add(&mut out, &cancel, &large).await.unwrap();
                out.writer_failed().await;
                assert!(out.failure().is_some());
                assert_eq!(out.read_on(in_transaction), in_transaction);
                // Told once: a second wait must not spin.
                let again = tokio::time::timeout(Duration::from_millis(20), out.writer_failed());
                assert!(again.await.is_err());
            }

            // The query fails before anyone looked at the file.
            disk.stalled.store(true, Ordering::SeqCst);
            let mut out = open(&folder, &disk, &cancel).await;
            add(&mut out, &cancel, &large).await.unwrap();
            disk.stalled.store(false, Ordering::SeqCst);
            while !folder.is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            assert_eq!(out.failure(), None);
            assert_eq!(out.discard().await, CsvError::Failed(full().to_string()));
        });
    }

    #[test]
    fn bytes_are_written_as_hex() {
        let folder = Folder::new();
        run(async {
            let cancel = CancellationToken::new();
            let mut out = open(&folder, &SlowDisk::default(), &cancel).await;
            let cells = |i| {
                Ok(Some(match i {
                    0 => Cell::Bytes(&[0, 0xaf]),
                    _ => Cell::Hex("00aF"),
                }))
            };
            out.row(&cancel, cells).await.unwrap();
            out.row(&cancel, |_| Ok(Some(Cell::Bytes(&[])))).await.unwrap();
            out.publish(&cancel).await.unwrap();
        });
        folder.holds(&[("people.csv", "\u{feff}id,text\r\n0x00AF,0x00AF\r\n0x,0x\r\n")]);
    }

    #[test]
    fn a_value_that_cannot_be_written_names_its_place() {
        let folder = Folder::new();
        run(async {
            let cancel = CancellationToken::new();
            let mut out = open(&folder, &SlowDisk::default(), &cancel).await;
            add(&mut out, &cancel, "fine").await.unwrap();
            let bad = |i| if i == 0 { Ok(None) } else { Err("not a date".to_owned()) };
            out.row(&cancel, bad).await.unwrap_err();
            let error = CsvError::Failed("Row 2, column \"text\": not a date".into());
            assert_eq!(out.discard().await, error);
        });
        folder.holds(&[]);
    }

    #[test]
    fn a_cancel_counts_until_the_file_is_placed() {
        let folder = Folder::new();
        run(async {
            // Before the last check.
            let cancel = CancellationToken::new();
            let mut out = open(&folder, &SlowDisk::default(), &cancel).await;
            add(&mut out, &cancel, "a").await.unwrap();
            cancel.cancel();
            assert_eq!(out.publish(&cancel).await, Err(CsvError::Cancelled));
            folder.holds(&[]);

            // The disk hangs in a write.
            let cancel = CancellationToken::new();
            let disk = SlowDisk::default();
            let mut out = open(&folder, &disk, &cancel).await;
            add(&mut out, &cancel, "a").await.unwrap();
            disk.stalled.store(true, Ordering::SeqCst);
            let stop = async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                cancel.cancel();
            };
            let (saved, ()) = tokio::join!(out.publish(&cancel), stop);
            assert_eq!(saved, Err(CsvError::Failed(NO_ANSWER.into())));
            // Its file is still claimed, and goes once the disk answers.
            let again = CsvOut::open(folder.target(), &CancellationToken::new(), |_| {}).await;
            assert!(matches!(again, Err(CsvError::Failed(_))));
            disk.stalled.store(false, Ordering::SeqCst);
            while !folder.is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }

            // In the rename: too late, so the answer is the truth.
            let cancel = CancellationToken::new();
            let disk = SlowDisk {
                stall_rename: true,
                ..Default::default()
            };
            let mut out = open(&folder, &disk, &cancel).await;
            add(&mut out, &cancel, "a").await.unwrap();
            disk.stalled.store(true, Ordering::SeqCst);
            let stop = async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                cancel.cancel();
                tokio::time::sleep(DISK_TIMEOUT + Duration::from_millis(100)).await;
                disk.stalled.store(false, Ordering::SeqCst);
            };
            let (saved, ()) = tokio::join!(out.publish(&cancel), stop);
            assert!(saved.is_ok());
        });
        folder.holds(&[("people.csv", "\u{feff}id,text\r\n1,a\r\n")]);
    }

    #[test]
    fn a_dropped_output_does_not_write_what_is_waiting() {
        let folder = Folder::new();
        let disk = SlowDisk::default();
        run(async {
            let cancel = CancellationToken::new();
            let mut out = open(&folder, &disk, &cancel).await;
            disk.stalled.store(true, Ordering::SeqCst);
            for _ in 0..5 {
                add(&mut out, &cancel, &"x".repeat(CHUNK)).await.unwrap();
            }
        });
        // Only the write that was going on ends.
        let written = disk.written.clone();
        disk.stalled.store(false, Ordering::SeqCst);
        while !folder.is_empty() {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(written.load(Ordering::SeqCst) <= 1);
    }

    #[test]
    fn dropping_the_output_deletes_the_file() {
        let folder = Folder::new();
        run(async {
            let cancel = CancellationToken::new();
            let mut out = open(&folder, &SlowDisk::default(), &cancel).await;
            add(&mut out, &cancel, "a").await.unwrap();
        });
        let started = Instant::now();
        while !folder.is_empty() {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
