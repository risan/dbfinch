//! Writes CSV files so that a failure never damages the file that is there.
//!
//! The data goes to a new file next to the target, which takes the target's
//! place once it is complete and on the disk.

use std::fs;
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, GENERIC_WRITE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW};
use windows::Win32::Security::{
    ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl, INHERITED_ACE,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
    UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows::Win32::Storage::FileSystem::{DELETE, MOVE_FILE_FLAGS, MoveFileExW};
use windows::core::HSTRING;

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
struct Writer;

impl Writer {
    fn new() -> Self {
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
trait Disk {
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

struct RealDisk;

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
        let file = self.file.as_mut().expect("open until it is published");
        self.disk.write(file, bytes)
    }

    /// Puts the file in its place.
    fn publish(mut self) -> io::Result<Option<OtherName>> {
        let file = self.file.take().expect("open until it is published");
        self.disk.sync(&file)?;
        // Windows does not rename an open file.
        drop(file);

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
        let saved = PartFile::create(&target, RealDisk).and_then(|mut part| {
            part.write(text.as_bytes())?;
            part.publish()
        });
        let _ = sender.send(saved.map_err(|e| e.to_string()));
        notify();
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TestDir;
    use std::cell::Cell;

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
        renames_to_refuse: Cell<usize>,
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
                renames_to_refuse: Cell::new(2),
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
            renames_to_refuse: Cell::new(1),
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
}
