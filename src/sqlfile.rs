//! Opens and saves `.sql` files. A file keeps its encoding and line ends, and a
//! file that another program changed is never replaced without asking.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};

use serde::{Deserialize, Serialize};
use windows::Win32::Globalization::{GetACP, MB_ERR_INVALID_CHARS, MultiByteToWideChar};

use crate::csv_file::{self, Disk, OtherName, RealDisk, Writer};

/// Typing gets slow in a larger text: at this size, a key takes about 0.2 s.
pub const MAX_BYTES: u64 = 8 * 1024 * 1024;

const UTF8_MARK: &[u8] = b"\xEF\xBB\xBF";
const UTF16_LE_MARK: &[u8] = b"\xFF\xFE";
const UTF16_BE_MARK: &[u8] = b"\xFE\xFF";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Encoding {
    #[default]
    Utf8,
    /// UTF-8 that starts with a byte order mark.
    Utf8Mark,
    Utf16Le,
    Utf16Be,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Format {
    pub encoding: Encoding,
    /// Lines end with `\r\n`, not `\n`.
    pub crlf: bool,
}

impl Default for Format {
    /// For a new file.
    fn default() -> Self {
        Self {
            encoding: Encoding::Utf8,
            crlf: true,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Loaded {
    /// Lines end with `\n` here, as everywhere in the editor.
    pub text: String,
    pub format: Format,
    /// The fingerprint of the file.
    pub print: String,
    /// It was in the old Windows encoding, and is saved as UTF-8 from now on.
    pub from_ansi: bool,
}

/// A fingerprint of some content (FNV-1a and the length). It is stored between
/// versions of the app, so it must never change. It finds accidents, not attacks.
pub struct Print {
    hash: u64,
    length: u64,
}

impl Print {
    fn new() -> Self {
        Self {
            hash: 0xcbf2_9ce4_8422_2325,
            length: 0,
        }
    }

    fn add(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.hash = (self.hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }

        self.length += bytes.len() as u64;
    }

    fn text(&self) -> String {
        format!("{:016x}-{}", self.hash, self.length)
    }
}

pub fn print(bytes: &[u8]) -> String {
    let mut print = Print::new();
    print.add(bytes);
    print.text()
}

/// The fingerprint of a file of any size.
fn print_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut print = Print::new();
    let mut buffer = vec![0; 64 * 1024];

    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Ok(print.text()),
            Ok(n) => print.add(&buffer[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

const NOT_TEXT: &str = "It does not look like a text file.";

pub fn decode(bytes: &[u8]) -> Result<Loaded, String> {
    let (text, encoding, from_ansi) = if let Some(rest) = bytes.strip_prefix(UTF8_MARK) {
        let text = std::str::from_utf8(rest).map_err(|_| "Its UTF-8 text is damaged.")?;
        (text.to_owned(), Encoding::Utf8Mark, false)
    } else if let Some(rest) = bytes.strip_prefix(UTF16_LE_MARK) {
        (utf16(rest, u16::from_le_bytes)?, Encoding::Utf16Le, false)
    } else if let Some(rest) = bytes.strip_prefix(UTF16_BE_MARK) {
        (utf16(rest, u16::from_be_bytes)?, Encoding::Utf16Be, false)
    } else if let Ok(text) = std::str::from_utf8(bytes) {
        (text.to_owned(), Encoding::Utf8, false)
    } else if bytes.contains(&0) {
        return Err(NOT_TEXT.into());
    } else {
        // With the mark, other programs do not take it for the old encoding.
        (ansi(bytes)?, Encoding::Utf8Mark, true)
    };

    if text.contains('\0') {
        return Err(NOT_TEXT.into());
    }

    let ends = text.matches('\n').count();
    let crlf = text.matches("\r\n").count();
    Ok(Loaded {
        format: Format {
            encoding,
            crlf: if ends == 0 {
                Format::default().crlf
            } else {
                crlf * 2 > ends
            },
        },
        text: if crlf > 0 { text.replace("\r\n", "\n") } else { text },
        print: print(bytes),
        from_ansi,
    })
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Result<String, String> {
    let (pairs, rest) = bytes.as_chunks::<2>();

    if !rest.is_empty() {
        return Err("Its UTF-16 text is damaged.".into());
    }

    char::decode_utf16(pairs.iter().map(|pair| unit(*pair)))
        .collect::<Result<String, _>>()
        .map_err(|_| "Its UTF-16 text is damaged.".into())
}

/// Text in the encoding that Windows used before Unicode.
fn ansi(bytes: &[u8]) -> Result<String, String> {
    const UTF8: u32 = 65001;
    const WESTERN: u32 = 1252;
    // Windows can be set to UTF-8 here, and this is not UTF-8.
    let page = match unsafe { GetACP() } {
        UTF8 => WESTERN,
        page => page,
    };
    // No character needs more units than bytes.
    let mut units = vec![0; bytes.len()];
    let length = unsafe { MultiByteToWideChar(page, MB_ERR_INVALID_CHARS, bytes, Some(&mut units)) };

    if length <= 0 {
        return Err(NOT_TEXT.into());
    }

    String::from_utf16(&units[..length as usize]).map_err(|_| NOT_TEXT.into())
}

pub fn encode(text: &str, format: Format) -> Vec<u8> {
    let with_ends;
    let text = if format.crlf {
        with_ends = text.replace('\n', "\r\n");
        &with_ends
    } else {
        text
    };

    match format.encoding {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Utf8Mark => [UTF8_MARK, text.as_bytes()].concat(),
        Encoding::Utf16Le => utf16_bytes(UTF16_LE_MARK, text, u16::to_le_bytes),
        Encoding::Utf16Be => utf16_bytes(UTF16_BE_MARK, text, u16::to_be_bytes),
    }
}

fn utf16_bytes(mark: &[u8], text: &str, bytes: fn(u16) -> [u8; 2]) -> Vec<u8> {
    let mut out = mark.to_vec();
    out.extend(text.encode_utf16().flat_map(bytes));
    out
}

/// Reads a file on its own thread. `notify` runs when the result can be received.
pub fn open(path: PathBuf, notify: impl FnOnce() + Send + 'static) -> Receiver<Result<Loaded, String>> {
    let (sender, receiver) = channel();
    std::thread::spawn(move || {
        let _ = sender.send(read(&path));
        notify();
    });
    receiver
}

fn read(path: &Path) -> Result<Loaded, String> {
    let information = std::fs::metadata(path).map_err(|e| e.to_string())?;

    if !information.is_file() {
        return Err("It is not a file.".into());
    }

    let too_large = |size: u64| {
        format!(
            "It has {:.1} MB, and DBFinch opens files up to {} MB.",
            size as f64 / 1024.0 / 1024.0,
            MAX_BYTES / 1024 / 1024
        )
    };

    if information.len() > MAX_BYTES {
        return Err(too_large(information.len()));
    }

    // It can have grown since.
    let mut bytes = Vec::with_capacity(information.len() as usize);
    let file = File::open(path).map_err(|e| e.to_string())?;
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;

    if bytes.len() as u64 > MAX_BYTES {
        return Err(too_large(bytes.len() as u64));
    }

    decode(&bytes)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Written {
    /// The fingerprint of the new file.
    pub print: String,
    /// The text is in this file. The chosen one could not be replaced.
    pub other: Option<OtherName>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SaveError {
    /// The file has another content than expected, with this fingerprint.
    Changed(String),
    Other(String),
}

pub type Saved = Result<Written, SaveError>;

/// Replaces a file on its own thread, but only if it still has the content with
/// the fingerprint `expected`, or is gone. `None` replaces whatever is there.
pub fn save(
    path: PathBuf,
    bytes: Vec<u8>,
    expected: Option<String>,
    notify: impl FnOnce() + Send + 'static,
) -> Receiver<Saved> {
    let (sender, receiver) = channel();
    // Counted here, so that a window that closes right away still waits for it.
    let writer = Writer::new();

    std::thread::spawn(move || {
        let _writer = writer;
        let _ = sender.send(write(&path, &bytes, expected.as_deref(), RealDisk));
        notify();
    });
    receiver
}

fn write(path: &Path, bytes: &[u8], expected: Option<&str>, disk: impl Disk) -> Saved {
    let mut changed = None;
    let mut check = |path: &Path| {
        let Some(expected) = expected else {
            return Ok(());
        };

        match print_file(path) {
            Ok(print) if print == expected => Ok(()),
            Ok(print) => {
                changed = Some(print);
                Err(io::Error::other("The file changed."))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    };

    // Once before the work, and once right before the new file takes its place.
    // Between that and the rename another program can still write: Windows has
    // no way to do both at once.
    let saved = check(path).and_then(|()| csv_file::replace(path, bytes, disk, &mut check));

    match (saved, changed) {
        (Ok(other), _) => Ok(Written {
            print: print(bytes),
            other,
        }),
        (Err(_), Some(print)) => Err(SaveError::Changed(print)),
        (Err(error), None) => Err(SaveError::Other(error.to_string())),
    }
}

/// A file to look at: whose tab, and what the tab expects in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Look {
    pub tab: u64,
    pub path: PathBuf,
    pub disk: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    Print(String),
    Missing,
    /// For example on a drive that is offline: says nothing about the file.
    Unreadable,
}

/// Reads the fingerprints of files on one thread.
pub fn look(files: Vec<Look>, notify: impl FnOnce() + Send + 'static) -> Receiver<Vec<(Look, Seen)>> {
    let (sender, receiver) = channel();
    std::thread::spawn(move || {
        let seen = files.into_iter().map(|file| {
            let seen = match print_file(&file.path) {
                Ok(print) => Seen::Print(print),
                Err(error) if error.kind() == io::ErrorKind::NotFound && folder_exists(&file.path) => Seen::Missing,
                Err(_) => Seen::Unreadable,
            };
            (file, seen)
        });
        let _ = sender.send(seen.collect());
        notify();
    });
    receiver
}

/// A missing drive is reported like a missing file.
fn folder_exists(path: &Path) -> bool {
    path.ancestors().last().is_some_and(Path::exists)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;

    use super::*;
    use crate::config::TestDir;

    const ENCODINGS: [Encoding; 4] = [Encoding::Utf8, Encoding::Utf8Mark, Encoding::Utf16Le, Encoding::Utf16Be];

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn untouched_files_keep_their_bytes() {
        for encoding in ENCODINGS {
            for crlf in [false, true] {
                let format = Format { encoding, crlf };

                for text in [
                    "",
                    "SELECT 1",
                    "SELECT 1\n",
                    "é東京😀\n\n-- x\n",
                    "a\rb\n",
                    "\u{feff}x\n",
                ] {
                    let bytes = encode(text, format);
                    // Without a mark, that character is one.
                    if encoding == Encoding::Utf8 && text.starts_with('\u{feff}') {
                        continue;
                    }
                    let loaded = decode(&bytes).unwrap();
                    assert_eq!(loaded.text, text, "{format:?}");
                    assert_eq!(loaded.format.encoding, encoding);
                    assert_eq!(encode(&loaded.text, loaded.format), bytes, "{format:?} {text:?}");
                    assert!(!loaded.from_ansi);
                }
            }
        }

        let odd = b"a\r\r\nb\r\n";
        let loaded = decode(odd).unwrap();
        assert_eq!(encode(&loaded.text, loaded.format), odd);
    }

    #[test]
    fn encodings_have_the_expected_bytes() {
        let bytes = |encoding| encode("é\n", Format { encoding, crlf: true });
        assert_eq!(bytes(Encoding::Utf8), b"\xC3\xA9\r\n");
        assert_eq!(bytes(Encoding::Utf8Mark), b"\xEF\xBB\xBF\xC3\xA9\r\n");
        assert_eq!(bytes(Encoding::Utf16Le), b"\xFF\xFE\xE9\0\r\0\n\0");
        assert_eq!(bytes(Encoding::Utf16Be), b"\xFE\xFF\0\xE9\0\r\0\n");
    }

    #[test]
    fn mixed_line_ends_follow_the_majority() {
        let ends = |text: &str| {
            let loaded = decode(text.as_bytes()).unwrap();
            assert!(!loaded.text.contains('\r'));
            loaded.format.crlf
        };
        assert!(ends("a\r\nb\r\nc\n"));
        assert!(!ends("a\r\nb\nc\n"));
        assert!(!ends("a\n"));
        assert!(ends("a"), "as in a new file");
    }

    #[test]
    fn refuses_what_is_not_text() {
        for bytes in [
            &b"PK\x03\x04\0\0\xFF"[..],
            b"SELECT\0 1",
            b"\xFF\xFEa\0b",
            b"\xFF\xFE\x00\xD8a\0",
            b"\xFF\xFEa\0\0\0",
            b"\xEF\xBB\xBF\xFF",
        ] {
            assert!(decode(bytes).is_err(), "{bytes:?}");
        }
    }

    #[test]
    fn reads_windows_text_and_saves_utf8() {
        let loaded = decode(b"caf\xE9\r\n").unwrap();
        assert!(loaded.from_ansi);
        assert_eq!(loaded.format.encoding, Encoding::Utf8Mark);
        assert_eq!(loaded.print, print(b"caf\xE9\r\n"));
        // The letter depends on the language of Windows.
        assert!(loaded.text.starts_with("caf") && loaded.text.ends_with('\n'));

        if matches!(unsafe { GetACP() }, 1252 | 65001) {
            assert_eq!(loaded.text, "café\n");
            assert_eq!(encode(&loaded.text, loaded.format), b"\xEF\xBB\xBFcaf\xC3\xA9\r\n");
        }
    }

    #[test]
    fn print_is_stable() {
        // Stored on users' disks: these values must never change.
        assert_eq!(print(b""), "cbf29ce484222325-0");
        assert_eq!(print(b"a"), "af63dc4c8601ec8c-1");
        assert_eq!(print("SELECT é".as_bytes()).split_once('-').unwrap().1, "9");
        assert_ne!(print(b"ab"), print(b"ba"));
    }

    #[test]
    fn saves_and_reads_back() {
        let temp = TestDir::new();
        let path = temp.dirs().root.join("é 東京.sql");
        let format = Format::default();
        let written = save(path.clone(), encode("SELECT 1\n", format), None, || {})
            .recv()
            .unwrap()
            .unwrap();
        assert_eq!(written.other, None);
        let loaded = open(path, || {}).recv().unwrap().unwrap();
        assert_eq!((loaded.text.as_str(), loaded.format), ("SELECT 1\n", format));
        assert_eq!(loaded.print, written.print);
    }

    #[test]
    fn does_not_overwrite_a_changed_file() {
        let temp = TestDir::new();
        let folder = temp.dirs().root;
        let path = folder.join("a.sql");
        fs::write(&path, "theirs").unwrap();
        let theirs = print(b"theirs");
        assert_eq!(
            write(&path, b"mine", Some(&print(b"old")), RealDisk),
            Err(SaveError::Changed(theirs.clone()))
        );
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
        assert_eq!(names(&folder), ["a.sql"]);

        write(&path, b"mine", Some(&theirs), RealDisk).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"mine");

        // A deleted file is made again.
        fs::remove_file(&path).unwrap();
        write(&path, b"mine", Some(&theirs), RealDisk).unwrap();
        assert_eq!(names(&folder), ["a.sql"]);
    }

    /// Something happens while the new file is written.
    struct BusyDisk<F: Fn()> {
        during: F,
        renames_to_refuse: Cell<usize>,
    }

    impl<F: Fn()> Disk for BusyDisk<F> {
        fn sync(&self, file: &File) -> io::Result<()> {
            (self.during)();
            file.sync_all()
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

    #[test]
    fn notices_a_change_during_the_save() {
        let temp = TestDir::new();
        let folder = temp.dirs().root;
        let path = folder.join("a.sql");
        fs::write(&path, "old").unwrap();
        let disk = BusyDisk {
            during: || fs::write(&path, "theirs").unwrap(),
            renames_to_refuse: Cell::new(0),
        };
        assert_eq!(
            write(&path, b"mine", Some(&print(b"old")), disk),
            Err(SaveError::Changed(print(b"theirs")))
        );
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
        assert_eq!(names(&folder), ["a.sql"]);
    }

    #[test]
    fn a_locked_file_fails_and_stays() {
        let temp = TestDir::new();
        let folder = temp.dirs().root;
        let path = folder.join("a.sql");
        fs::write(&path, "old").unwrap();
        // Lets others read and write, but not replace the file.
        let other = fs::OpenOptions::new().read(true).share_mode(3).open(&path).unwrap();
        let saved = write(&path, b"mine", Some(&print(b"old")), RealDisk);
        assert!(matches!(saved, Err(SaveError::Other(_))), "{saved:?}");
        drop(other);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(names(&folder), ["a.sql"]);
    }

    #[test]
    fn a_lock_during_the_save_keeps_a_second_file() {
        let temp = TestDir::new();
        let folder = temp.dirs().root;
        let path = folder.join("a.sql");
        fs::write(&path, "old").unwrap();
        let disk = BusyDisk {
            during: || {},
            renames_to_refuse: Cell::new(1),
        };
        let written = write(&path, b"mine", Some(&print(b"old")), disk).unwrap();
        assert_eq!(written.other.unwrap().name, "a (2).sql");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read(folder.join("a (2).sql")).unwrap(), b"mine");
    }

    #[test]
    fn an_unreadable_file_is_not_missing() {
        let temp = TestDir::new();
        let path = temp.dirs().root.join("a.sql");
        fs::write(&path, "old").unwrap();
        // Nobody else may open it.
        let other = fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let saved = write(&path, b"mine", Some(&print(b"old")), RealDisk);
        assert!(matches!(saved, Err(SaveError::Other(_))), "{saved:?}");

        let at = |name: &str| Look {
            tab: 1,
            path: temp.dirs().root.join(name),
            disk: String::new(),
        };
        let offline = Look {
            path: r"\\?\Volume{00000000-0000-0000-0000-000000000000}\a.sql".into(),
            ..at("")
        };
        let seen = look(vec![at("a.sql"), at("b.sql"), offline.clone()], || {})
            .recv()
            .unwrap();
        assert_eq!(seen[0].1, Seen::Unreadable);
        assert_eq!(seen[1].1, Seen::Missing);
        assert_eq!(seen[2], (offline, Seen::Unreadable));
        drop(other);
        let seen = look(vec![at("a.sql")], || {}).recv().unwrap();
        assert_eq!(seen[0].1, Seen::Print(print(b"old")));
    }

    #[test]
    fn refuses_large_files_and_folders() {
        let temp = TestDir::new();
        let folder = temp.dirs().root;
        let path = folder.join("a.sql");
        fs::write(&path, vec![b'a'; MAX_BYTES as usize]).unwrap();
        assert_eq!(read(&path).unwrap().text.len() as u64, MAX_BYTES);
        fs::write(&path, vec![b'a'; MAX_BYTES as usize * 3 / 2]).unwrap();
        assert_eq!(
            read(&path).unwrap_err(),
            "It has 12.0 MB, and DBFinch opens files up to 8 MB."
        );
        assert_eq!(read(&folder).unwrap_err(), "It is not a file.");
        assert!(read(&folder.join("none.sql")).is_err());
    }
}
