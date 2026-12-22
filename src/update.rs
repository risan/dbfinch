//! Updates from GitHub releases.
//!
//! Every release carries `dbfinch.exe.minisig`. Its signed comment names the
//! version, so that small file answers "is there anything newer?". The program
//! is installed only if the signature matches it, with a key that is not on GitHub.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use minisign_verify::{PublicKey, Signature};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::config::{self, AppDirs, UpdateCheck};

const PUBLIC_KEY: &str = "RWTGW4f/D2RroJhznY4sT5dekpqms1ELKpMen6HhtUdqCS80sWpCRlDR";
const RELEASES: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases");
const PROGRAM: &str = "dbfinch.exe";
const COMMENT: &str = "dbfinch ";
const MAX_SIGNATURE: u64 = 4 * 1024;
const MAX_PROGRAM: u64 = 64 * 1024 * 1024;
const CHECK_EVERY: u64 = 24 * 60 * 60;
/// Startup work waits this long. A program that ran for a while also proves that
/// the one it replaced is no longer needed.
const SETTLE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 3]);

impl Version {
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("the package version is three numbers")
    }

    /// Exactly `1.2.3`: the text becomes part of a URL and of a file name.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(|part| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| part.parse().ok()).flatten()
        });
        let version = Self([parts.next()??, parts.next()??, parts.next()??]);
        parts.next().is_none().then_some(version)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}.{patch}")
    }
}

/// A published version, as its signature file describes it. Nothing here is
/// trusted until `download` has checked the signature against the program.
#[derive(Clone, Debug)]
pub struct Release {
    pub version: Version,
    signature: String,
}

impl Release {
    fn read(signature: String) -> Option<Self> {
        let decoded = Signature::decode(&signature).ok()?;
        let version = Version::parse(decoded.trusted_comment().strip_prefix(COMMENT)?)?;
        Some(Self { version, signature })
    }

    pub fn notes_url(&self) -> String {
        format!("{RELEASES}/tag/v{}", self.version)
    }
}

pub fn download_page() -> String {
    format!("{RELEASES}/latest")
}

/// Where releases come from, and the key they must be signed with.
struct Source {
    agent: ureq::Agent,
    releases: String,
    key: PublicKey,
}

impl Source {
    fn github() -> Self {
        Self::new(RELEASES, PUBLIC_KEY, true)
    }

    fn new(releases: &str, key: &str, https_only: bool) -> Self {
        // The same TLS as the database connections: Windows and its certificates.
        let tls = TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        let agent = ureq::Agent::config_builder()
            .https_only(https_only)
            .tls_config(tls)
            .user_agent("dbfinch")
            .timeout_resolve(Some(Duration::from_secs(15)))
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(15)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .build()
            .new_agent();

        Self {
            agent,
            releases: releases.to_owned(),
            key: PublicKey::from_base64(key).expect("the update key is valid"),
        }
    }

    /// The latest release, or `None` if it has no signature this app can read.
    fn latest(&self) -> Result<Option<Release>, String> {
        let url = format!("{}/latest/download/{PROGRAM}.minisig", self.releases);

        match self.fetch(&url, MAX_SIGNATURE, |_| {}) {
            Ok(bytes) => Ok(String::from_utf8(bytes).ok().and_then(Release::read)),
            Err(ureq::Error::StatusCode(404)) => Ok(None),
            Err(error) => Err(format!("Could not reach GitHub: {error}")),
        }
    }

    /// The program of this release, once its signature has been checked.
    fn download(&self, release: &Release, progress: impl FnMut(u8)) -> Result<Vec<u8>, String> {
        let url = format!("{}/download/v{}/{PROGRAM}", self.releases, release.version);
        let program = self
            .fetch(&url, MAX_PROGRAM, progress)
            .map_err(|error| format!("The download failed: {error}"))?;
        let signature = Signature::decode(&release.signature).map_err(|error| error.to_string())?;

        // This covers the comment too, and so the version.
        self.key
            .verify(&program, &signature, false)
            .map_err(|_| "The download is not signed by DBFinch, so it was not installed.".to_owned())?;
        Ok(program)
    }

    fn fetch(&self, url: &str, limit: u64, mut progress: impl FnMut(u8)) -> Result<Vec<u8>, ureq::Error> {
        let response = self.agent.get(url).call()?;
        let total = response.body().content_length().unwrap_or(0);
        let mut reader = response.into_body().into_with_config().limit(limit).reader();
        let mut bytes = Vec::with_capacity(total.min(limit) as usize);
        let mut chunk = [0; 32 * 1024];

        loop {
            let read = reader.read(&mut chunk)?;

            if read == 0 {
                return Ok(bytes);
            }

            bytes.extend_from_slice(&chunk[..read]);

            if let Some(percent) = (bytes.len() as u64 * 100).checked_div(total) {
                progress(percent.min(100) as u8);
            }
        }
    }
}

// ----- Files -----

fn beside(exe: &Path, version: Version, ending: &str) -> PathBuf {
    let stem = exe.file_stem().unwrap_or_default().to_string_lossy();
    exe.with_file_name(format!("{stem}-{version}.{ending}"))
}

/// Puts the new program in place of the running one. Windows does not let anyone
/// overwrite a running program, but it can be renamed.
fn install(exe: &Path, program: &[u8], current: Version, new: Version) -> io::Result<()> {
    let staged = beside(exe, new, "new.exe");
    let old = beside(exe, current, "old.exe");

    let swap = || {
        let mut file = fs::File::create(&staged)?;
        io::Write::write_all(&mut file, program)?;
        file.sync_all()?;
        drop(file);
        fs::rename(exe, &old)?;
        fs::rename(&staged, exe).inspect_err(|_| {
            let _ = fs::rename(&old, exe);
        })
    };

    swap().inspect_err(|_| {
        let _ = fs::remove_file(&staged);
    })
}

/// Deletes the programs that earlier updates replaced.
fn remove_old(exe: &Path, current: Version) {
    let stem = exe.file_stem().unwrap_or_default().to_string_lossy();
    let prefix = format!("{stem}-");

    let Some(Ok(entries)) = exe.parent().map(fs::read_dir) else {
        return;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let version = name
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix)?.strip_suffix(".old.exe"))
            .and_then(Version::parse);

        if version.is_some_and(|version| version < current) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

// ----- What the window sees -----

pub enum State {
    Idle,
    Checking,
    UpToDate,
    CheckFailed(String),
    Available(Release),
    Downloading(Version),
    /// The new program is in place and runs from the next start.
    Installed(Version),
    Failed(Release, String),
}

enum Message {
    Checked {
        result: Result<Option<Release>, String>,
        asked: bool,
    },
    Installed(Result<Version, (Release, String)>),
}

pub struct Updater {
    pub state: State,
    /// Start the program again after this window has closed.
    pub restart: Arc<AtomicBool>,
    dirs: AppDirs,
    percent: Arc<AtomicU8>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    sender: Sender<Message>,
    receiver: Receiver<Message>,
}

impl Updater {
    pub fn new(dirs: AppDirs, repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (sender, receiver) = channel();
        Self {
            state: State::Idle,
            restart: Arc::default(),
            dirs,
            percent: Arc::default(),
            repaint,
            sender,
            receiver,
        }
    }

    /// Cleans up after the last update and, if wanted, looks for the next one.
    pub fn start(&self, look: bool) {
        let dirs = self.dirs.clone();
        self.run(move |_| {
            thread::sleep(SETTLE);

            if let Ok(exe) = std::env::current_exe() {
                remove_old(&exe, Version::current());
            }

            look.then(|| Message::Checked {
                result: check(&dirs, false),
                asked: false,
            })
        });
    }

    pub fn check_now(&mut self) {
        let dirs = self.dirs.clone();
        self.state = State::Checking;
        self.run(move |_| {
            Some(Message::Checked {
                result: check(&dirs, true),
                asked: true,
            })
        });
    }

    pub fn install(&mut self, release: Release) {
        let percent = self.percent.clone();
        percent.store(0, Ordering::Relaxed);
        self.state = State::Downloading(release.version);
        self.run(move |repaint| {
            let progress = |now| {
                if percent.swap(now, Ordering::Relaxed) != now {
                    repaint();
                }
            };
            let result = Source::github().download(&release, progress).and_then(|program| {
                std::env::current_exe()
                    .and_then(|exe| install(&exe, &program, Version::current(), release.version))
                    .map_err(|error| format!("Could not replace the program file: {error}"))
            });
            Some(Message::Installed(match result {
                Ok(()) => Ok(release.version),
                Err(error) => Err((release, error)),
            }))
        });
    }

    pub fn percent(&self) -> u8 {
        self.percent.load(Ordering::Relaxed)
    }

    /// Takes in finished work. True when an installation has just completed.
    pub fn poll(&mut self) -> bool {
        let mut installed = false;

        while let Ok(message) = self.receiver.try_recv() {
            installed |= matches!(message, Message::Installed(Ok(_)));
            self.receive(message);
        }

        installed
    }

    fn receive(&mut self, message: Message) {
        let busy = matches!(self.state, State::Downloading(_) | State::Installed(_));

        self.state = match message {
            Message::Installed(Ok(version)) => State::Installed(version),
            Message::Installed(Err((release, error))) => State::Failed(release, error),
            // The startup check can finish after the user has already moved on.
            Message::Checked { .. } if busy => return,
            Message::Checked {
                result: Ok(Some(release)),
                ..
            } => State::Available(release),
            // Nobody asked, so there is nothing to say.
            Message::Checked { asked: false, .. } => return,
            Message::Checked { result: Ok(None), .. } => State::UpToDate,
            Message::Checked { result: Err(error), .. } => State::CheckFailed(error),
        };
    }

    fn run(&self, work: impl FnOnce(&dyn Fn()) -> Option<Message> + Send + 'static) {
        let sender = self.sender.clone();
        let repaint = self.repaint.clone();
        thread::spawn(move || {
            if let Some(message) = work(&*repaint) {
                let _ = sender.send(message);
                repaint();
            }
        });
    }
}

/// Looks for a newer version, on GitHub at most once a day unless asked to.
fn check(dirs: &AppDirs, asked: bool) -> Result<Option<Release>, String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    check_with(&Source::github(), dirs, asked, now, Version::current())
}

fn check_with(
    source: &Source,
    dirs: &AppDirs,
    asked: bool,
    now: u64,
    current: Version,
) -> Result<Option<Release>, String> {
    let last = config::load_update_check(dirs);
    // A clock that was set back must not stop the checks.
    let recent = now >= last.at && now - last.at < CHECK_EVERY;

    let release = if recent && !asked {
        Release::read(last.signature)
    } else {
        let release = source.latest()?;
        let check = UpdateCheck {
            at: now,
            signature: release.as_ref().map(|r| r.signature.clone()).unwrap_or_default(),
        };
        let _ = config::save_update_check(dirs, &check);
        release
    };

    Ok(release.filter(|release| release.version > current))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    use super::*;
    use crate::config::TestDir;

    // Made with rsign and a throwaway key, over the text "new program".
    const TEST_KEY: &str = "RWSqsSUdcpqIx4308N56jtHTybhdAl240c+2kWEp296QEx0cRCOyKU4P";
    const NEW: &str = "untrusted comment: test\nRUSqsSUdcpqIx0RLAiXquO80osW21zmr0962DiJg93FK3klyILGXOW2YqY07sDr7CZoe3T2b83fXZz0oi7eJHnOZEyzzqALGYQQ=\ntrusted comment: dbfinch 99.0.0\nETyLBlxtGSATTBqrgza3HrYhbAIOVXuUcLzC1obFWyYk1T8IiOtLXlf/mAfunWbayRA2qcNiUdE/S1dNbQH0Aw==\n";
    const OLD: &str = "untrusted comment: test\nRUSqsSUdcpqIx0kpMt4ZcrSkoEhrSv0ollc/UXZ5tQ9MN7tLYUPbboDFnSd4y4tkmBuiUTBpnsVe3eW5MyOEQsxAQfuf33Oe6wg=\ntrusted comment: dbfinch 0.0.1\nxY1O36qqlIfkF7v+bjNEQUjq09l/MGvMlcNzRNRHHgMTQ6JJU7BWp1pFA/IKWP7kCzY3cXhdc/lKrenxdIMBDQ==\n";
    const V1: Version = Version([1, 0, 0]);

    /// Serves files over HTTP and remembers which paths were asked for.
    fn serve(files: Vec<(&'static str, String)>) -> (Source, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();

        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let path = lines.next().unwrap().unwrap().split(' ').nth(1).unwrap().to_owned();
                while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                let body = files.iter().find(|(name, _)| *name == path).map(|(_, body)| body);
                let status = if body.is_some() { "200 OK" } else { "404 Not Found" };
                let body = body.map_or("", String::as_str);
                log.lock().unwrap().push(path);
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        (Source::new(&address, TEST_KEY, false), asked)
    }

    fn files(signature: &str, program: &str) -> Vec<(&'static str, String)> {
        vec![
            ("/latest/download/dbfinch.exe.minisig", signature.into()),
            ("/download/v99.0.0/dbfinch.exe", program.into()),
        ]
    }

    #[test]
    fn versions_are_three_plain_numbers_and_compare_as_numbers() {
        assert!(Version::parse("0.10.0") > Version::parse("0.9.9"));
        assert_eq!(Version::parse("1.2.3").unwrap().to_string(), "1.2.3");

        for bad in ["1.2", "1.2.3.4", "1.2.x", "1..3", "+1.2.3", "1.2.3/../x", " 1.2.3", ""] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn finds_downloads_and_verifies_a_newer_release() {
        let temp = TestDir::new();
        let (source, _) = serve(files(NEW, "new program"));
        let release = check_with(&source, &temp.dirs(), false, 1_000_000, V1)
            .unwrap()
            .unwrap();
        assert_eq!(release.version.to_string(), "99.0.0");

        let mut percent = 0;
        let program = source.download(&release, |now| percent = now).unwrap();
        assert_eq!(program, b"new program");
        assert_eq!(percent, 100);
    }

    #[test]
    fn refuses_anything_the_key_did_not_sign() {
        let release = Release::read(NEW.into()).unwrap();
        let (tampered, _) = serve(files(NEW, "bad program"));
        assert!(tampered.download(&release, |_| {}).unwrap_err().contains("not signed"));

        // An old signed program must not pass as a new one.
        let relabeled = Release::read(OLD.replace("dbfinch 0.0.1", "dbfinch 99.0.0")).unwrap();
        let (genuine, _) = serve(files(NEW, "new program"));
        assert!(genuine.download(&relabeled, |_| {}).unwrap_err().contains("not signed"));

        // Signed, but with another key.
        let mut other = genuine;
        other.key = PublicKey::from_base64(PUBLIC_KEY).unwrap();
        assert!(other.download(&release, |_| {}).unwrap_err().contains("not signed"));
    }

    #[test]
    fn offers_nothing_for_old_missing_or_unreadable_releases() {
        for signature in [OLD, "not a signature"] {
            let temp = TestDir::new();
            let (source, _) = serve(files(signature, ""));
            assert!(check_with(&source, &temp.dirs(), true, 0, V1).unwrap().is_none());
        }

        let temp = TestDir::new();
        let (source, _) = serve(Vec::new());
        assert!(check_with(&source, &temp.dirs(), true, 0, V1).unwrap().is_none());
    }

    #[test]
    fn asks_once_a_day_and_remembers_the_answer() {
        let temp = TestDir::new();
        let dirs = temp.dirs();
        let (source, asked) = serve(files(NEW, ""));
        let start = 1_000_000;
        let check = |by_hand, now| check_with(&source, &dirs, by_hand, now, V1).unwrap().is_some();
        let count = || asked.lock().unwrap().len();

        assert!(check(false, start));
        assert!(check(false, start + CHECK_EVERY - 1));
        assert_eq!(count(), 1);
        assert!(check(true, start + 1));
        assert_eq!(count(), 2);
        assert!(check(false, start + 1 + CHECK_EVERY));
        assert_eq!(count(), 3);
        assert!(check(false, start - 500));
        assert_eq!(count(), 4);

        // Once updated, the remembered release is no longer news.
        let updated = Version::parse("99.0.0").unwrap();
        assert!(check_with(&source, &dirs, false, start, updated).unwrap().is_none());
    }

    #[test]
    fn replaces_the_program_and_later_removes_the_old_one() {
        let temp = TestDir::new();
        let root = temp.dirs().root;
        let exe = root.join("my dbfinch.exe");
        let new = Version::parse("1.10.0").unwrap();
        let keep = root.join("my dbfinch-notes.old.exe");
        fs::write(&exe, "old").unwrap();
        fs::write(&keep, "mine").unwrap();

        install(&exe, b"new", V1, new).unwrap();
        let old = root.join("my dbfinch-1.0.0.old.exe");
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        assert_eq!(fs::read(&old).unwrap(), b"old");

        remove_old(&exe, new);
        assert!(!old.exists());
        assert!(keep.exists() && exe.exists());
    }

    #[test]
    fn a_failed_swap_leaves_the_program_as_it_was() {
        let temp = TestDir::new();
        let root = temp.dirs().root;
        let exe = root.join("dbfinch.exe");
        fs::write(&exe, "old").unwrap();
        // A folder in the way of the rename.
        fs::create_dir(root.join("dbfinch-1.0.0.old.exe")).unwrap();

        assert!(install(&exe, b"new", V1, Version([2, 0, 0])).is_err());
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert!(!root.join("dbfinch-2.0.0.new.exe").exists());
    }

    #[test]
    fn a_startup_check_stays_quiet_and_never_interrupts_an_update() {
        let temp = TestDir::new();
        let mut updater = Updater::new(temp.dirs(), Arc::new(|| {}));
        let checked = |result, asked| Message::Checked { result, asked };

        updater.receive(checked(Err("offline".into()), false));
        assert!(matches!(updater.state, State::Idle));
        updater.receive(checked(Err("offline".into()), true));
        assert!(matches!(updater.state, State::CheckFailed(_)));

        let release = Release::read(NEW.into()).unwrap();
        updater.state = State::Downloading(release.version);
        updater.receive(checked(Ok(Some(release)), false));
        assert!(matches!(updater.state, State::Downloading(_)));
    }
}
