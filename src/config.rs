//! Connections and settings, stored as TOML in `%APPDATA%\dbfinch\`.
//! Passwords never go here: they live in Windows Credential Manager.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sqlfile::Format;

pub const APP_NAME: &str = "DBFinch";
pub const APP_ID: &str = "dbfinch";
pub(crate) const LEGACY_APP_IDS: [&str; 2] = ["sqldesk", "jb-db-browser"];
pub const RDS_BUNDLE_FILE: &str = "rds-global-bundle.pem";
pub const RDS_BUNDLE_PEM: &str = include_str!("../assets/rds-global-bundle.pem");
pub const DEFAULT_ROW_CAP: usize = 1_000;
pub const MAX_ROW_CAP: usize = 50_000;
pub const DEFAULT_TABLE_ROWS: usize = 100;
/// Text sizes offered in Settings, in percent.
pub const TEXT_SCALES: [u16; 5] = [90, 100, 110, 125, 150];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Engine {
    SqlServer,
    Postgres,
    MySql,
}

impl Engine {
    pub const ALL: [Engine; 3] = [Engine::SqlServer, Engine::Postgres, Engine::MySql];

    pub fn label(self) -> &'static str {
        match self {
            Engine::SqlServer => "SQL Server",
            Engine::Postgres => "PostgreSQL",
            Engine::MySql => "MySQL",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Engine::SqlServer => 1433,
            Engine::Postgres => 5432,
            Engine::MySql => 3306,
        }
    }

    pub fn quote_ident(self, name: &str) -> String {
        match self {
            Engine::SqlServer => format!("[{}]", name.replace(']', "]]")),
            Engine::Postgres => format!("\"{}\"", name.replace('"', "\"\"")),
            Engine::MySql => format!("`{}`", name.replace('`', "``")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum EnvTag {
    Local,
    Staging,
    Prod,
    #[default]
    Other,
}

impl EnvTag {
    pub const ALL: [EnvTag; 4] = [EnvTag::Local, EnvTag::Staging, EnvTag::Prod, EnvTag::Other];

    pub fn label(self) -> &'static str {
        match self {
            EnvTag::Local => "Local",
            EnvTag::Staging => "Staging",
            EnvTag::Prod => "Prod",
            EnvTag::Other => "Other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TlsMode {
    /// No encryption.
    Off,
    /// Encrypt and verify the server certificate.
    #[default]
    Verify,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TlsSettings {
    pub mode: TlsMode,
    /// Skip certificate checks. Allowed only on connections tagged Local.
    pub trust_server_cert: bool,
    /// Path to a PEM file of trusted CAs. `rds` means the embedded AWS RDS bundle.
    pub ca_file: String,
    /// The name the certificate must carry, when it differs from `host` (tunnels).
    pub cert_hostname: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub engine: Engine,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub tls: TlsSettings,
    pub env: EnvTag,
    /// Custom color; `None` uses the environment color.
    pub color: Option<[u8; 3]>,
    pub read_only: bool,
    /// Probe the port every 3 s (tunnels, Tailscale).
    pub probe_port: bool,
    /// What to do when the port is down.
    pub probe_hint: String,
    /// Disabled presets show in the list but cannot connect.
    pub enabled: bool,
}

impl Connection {
    /// Whether a session opened with the other settings is as good as a new one:
    /// only what the app shows, asks or watches differs.
    pub fn same_session(&self, other: &Self) -> bool {
        let other = Self {
            name: self.name.clone(),
            env: self.env,
            color: self.color,
            probe_port: self.probe_port,
            probe_hint: self.probe_hint.clone(),
            ..other.clone()
        };
        *self == other
    }
}

impl Default for Connection {
    fn default() -> Self {
        Self {
            id: new_id(),
            name: String::new(),
            engine: Engine::Postgres,
            host: "127.0.0.1".into(),
            port: Engine::Postgres.default_port(),
            database: String::new(),
            user: String::new(),
            tls: TlsSettings::default(),
            env: EnvTag::Other,
            color: None,
            read_only: false,
            probe_port: false,
            probe_hint: String::new(),
            enabled: true,
        }
    }
}

impl Connection {
    /// Checks the form rules. Returns the first problem found.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("Give the connection a name.".into());
        }

        if self.host.trim().is_empty() {
            return Err("Host is empty.".into());
        }

        if self.port == 0 {
            return Err("Port must be between 1 and 65535.".into());
        }

        if self.tls.trust_server_cert && self.env != EnvTag::Local {
            return Err(
                "\"Trust server certificate\" skips certificate checks and is allowed only on connections tagged Local."
                    .into(),
            );
        }

        Ok(())
    }

    /// Resolves the CA file setting to a path on disk.
    pub fn ca_path(&self, dirs: &AppDirs) -> Option<PathBuf> {
        let ca = self.tls.ca_file.trim();

        if ca.is_empty() {
            return None;
        }

        if ca.eq_ignore_ascii_case("rds") {
            return Some(dirs.rds_bundle());
        }

        Some(PathBuf::from(ca))
    }

    /// The host to connect to: an IPv6 address without its URL brackets.
    pub fn host_name(&self) -> &str {
        let host = self.host.trim();
        host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host)
    }

    pub fn address(&self) -> String {
        match self.host_name() {
            host if host.contains(':') => format!("[{host}]:{}", self.port),
            host => format!("{host}:{}", self.port),
        }
    }
}

pub fn new_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let counter = ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("c{:x}{:04x}", nanos, counter & 0xffff)
}

static ID_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A connection pasted as a URL, plus the password taken out of it.
pub struct ParsedUrl {
    pub engine: Engine,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: Option<String>,
    pub tls_mode: TlsMode,
}

/// Parses `postgres://…`, `mysql://…` and `sqlserver://…` URLs.
pub fn parse_connection_url(text: &str) -> Result<ParsedUrl, String> {
    let url = url::Url::parse(text.trim()).map_err(|e| format!("Not a valid URL: {e}"))?;
    let engine = match url.scheme() {
        "postgres" | "postgresql" => Engine::Postgres,
        "mysql" | "mariadb" => Engine::MySql,
        "sqlserver" | "mssql" => Engine::SqlServer,
        other => {
            return Err(format!(
                "Unknown URL scheme \"{other}\". Use postgres://, mysql:// or sqlserver://."
            ));
        }
    };

    let host = url.host_str().ok_or("The URL has no host.")?.to_owned();
    let port = url.port().unwrap_or(engine.default_port());
    let decode = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned();
    let user = decode(url.username());
    let password = url.password().map(decode);
    let database = decode(url.path().trim_start_matches('/'));

    let mut tls_mode = TlsMode::Verify;

    for (key, value) in url.query_pairs() {
        let key = key.to_ascii_lowercase();
        let value = value.to_ascii_lowercase();

        if (key == "sslmode" || key == "ssl-mode") && (value == "disable" || value == "disabled") {
            tls_mode = TlsMode::Off;
        }
    }

    Ok(ParsedUrl {
        engine,
        host,
        port,
        database,
        user,
        password,
        tls_mode,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemeChoice,
    pub row_cap: usize,
    /// Rows a table tab asks for.
    pub table_rows: usize,
    /// Size of all text and controls, in percent.
    pub text_scale: u16,
    /// Look for a new version of the app once a day.
    pub check_updates: bool,
    pub last_connection: Option<String>,
    pub last_database: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::System,
            row_cap: DEFAULT_ROW_CAP,
            table_rows: DEFAULT_TABLE_ROWS,
            text_scale: 100,
            check_updates: true,
            last_connection: None,
            last_database: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedTab {
    pub title: String,
    pub sql: String,
    pub connection: Option<String>,
    pub database: Option<String>,
    /// Last, as TOML wants it. A file entry that this version does not
    /// understand must not cost the text, or the other tabs.
    #[serde(deserialize_with = "or_none")]
    pub file: Option<SavedFile>,
}

/// The `.sql` file of a tab.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedFile {
    pub path: String,
    /// The fingerprint that the file should have.
    pub disk: String,
    /// The text of the tab is not in the file.
    pub unsaved: bool,
    /// The user was not told yet that saving changes the encoding.
    #[serde(default)]
    pub from_ansi: bool,
    pub format: Format,
}

fn or_none<'de, T: serde::de::DeserializeOwned, D: serde::Deserializer<'de>>(from: D) -> Result<Option<T>, D::Error> {
    Ok(toml::Value::deserialize(from)?.try_into().ok())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedState {
    pub tabs: Vec<SavedTab>,
    pub active_tab: usize,
}

/// When the app last asked for a new version, and the signature file it got.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateCheck {
    pub at: u64,
    pub signature: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct ConnectionsFile {
    connections: Vec<Connection>,
}

/// Where the app keeps its files.
#[derive(Clone, Debug)]
pub struct AppDirs {
    pub root: PathBuf,
}

impl AppDirs {
    /// `%APPDATA%\dbfinch`, or an explicit configuration directory.
    pub fn from_env() -> Self {
        Self {
            root: config_dir_override().unwrap_or_else(|| {
                std::env::var_os("APPDATA")
                    .map_or_else(|| PathBuf::from("."), PathBuf::from)
                    .join(APP_ID)
            }),
        }
    }

    /// Move settings before the window or app loads any persisted state.
    pub fn migrate_legacy(&self) -> io::Result<()> {
        if config_dir_override().is_some() {
            return Ok(());
        }

        self.migrate_default()
    }

    fn migrate_default(&self) -> io::Result<()> {
        for app_id in LEGACY_APP_IDS {
            self.migrate_from(&self.root.with_file_name(app_id))?;
        }

        Ok(())
    }

    fn migrate_from(&self, legacy: &Path) -> io::Result<()> {
        for name in [
            "connections.toml",
            "settings.toml",
            "state.toml",
            "window",
            "presets.toml",
            RDS_BUNDLE_FILE,
        ] {
            move_legacy_file(&legacy.join(name), &self.root.join(name))?;
        }

        // Older versions let eframe choose its own persistence location.
        move_legacy_file(&legacy.join("data").join("app.ron"), &self.window_state())?;

        let entries = match fs::read_dir(legacy.join("history")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };

        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == "jsonl") {
                move_legacy_file(&path, &self.root.join("history").join(entry.file_name()))?;
            }
        }

        Ok(())
    }

    pub fn ensure(&self) {
        let _ = std::fs::create_dir_all(self.root.join("history"));
        let bundle = self.rds_bundle();

        if !bundle.exists() {
            let _ = std::fs::write(&bundle, RDS_BUNDLE_PEM);
        }
    }

    pub fn connections_file(&self) -> PathBuf {
        self.root.join("connections.toml")
    }

    pub fn presets_file(&self) -> PathBuf {
        self.root.join("presets.toml")
    }

    pub fn settings_file(&self) -> PathBuf {
        self.root.join("settings.toml")
    }

    pub fn state_file(&self) -> PathBuf {
        self.root.join("state.toml")
    }

    fn update_file(&self) -> PathBuf {
        self.root.join("update.toml")
    }

    pub fn history_file(&self, connection_id: &str) -> PathBuf {
        let safe: String = connection_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
            .collect();
        self.root.join("history").join(format!("{safe}.jsonl"))
    }

    pub fn rds_bundle(&self) -> PathBuf {
        self.root.join(RDS_BUNDLE_FILE)
    }

    pub fn window_state(&self) -> PathBuf {
        self.root.join("window")
    }
}

fn config_dir_override() -> Option<PathBuf> {
    std::env::var_os("DBFINCH_CONFIG_DIR")
        .or_else(|| std::env::var_os("SQLDESK_CONFIG_DIR"))
        .or_else(|| std::env::var_os("JBDB_CONFIG_DIR"))
        .map(PathBuf::from)
}

fn move_legacy_file(source: &Path, destination: &Path) -> io::Result<()> {
    match fs::symlink_metadata(source) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }

    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }

    // Linking publishes a complete file and fails atomically if another
    // instance has already created the destination.
    match fs::hard_link(source, destination) {
        Ok(()) => match fs::remove_file(source) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists) => Ok(()),
        Err(error) => Err(error),
    }
}

fn read_toml<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).unwrap_or_else(|_| {
            keep_unreadable_copy(path);
            T::default()
        }),
        Err(_) => T::default(),
    }
}

/// The app saves over a file it cannot parse: keep the user's text beside it.
fn keep_unreadable_copy(path: &Path) {
    let _ = fs::copy(path, path.with_extension("toml.bak"));
}

fn write_toml<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let text = toml::to_string_pretty(value).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Loads saved connections, or imports local presets on first use.
pub fn load_connections(dirs: &AppDirs) -> Result<Vec<Connection>, String> {
    let path = dirs.connections_file();
    if let Some(saved) = read_connections(&path)? {
        return Ok(saved.connections);
    }

    let Some(mut presets) = read_connections(&dirs.presets_file())? else {
        return Ok(Vec::new());
    };

    for connection in &mut presets.connections {
        if connection.env == EnvTag::Prod {
            connection.read_only = true;
        }
    }

    if !presets.connections.is_empty() {
        let text = toml::to_string_pretty(&presets).map_err(|error| error.to_string())?;
        let tmp = path.with_extension(format!("{}.tmp", new_id()));
        let result = fs::write(&tmp, text).and_then(|()| fs::hard_link(&tmp, &path));
        let _ = fs::remove_file(tmp);

        match result {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Ok(read_connections(&path)?.unwrap_or_default().connections);
            }
            Err(error) => return Err(format!("Could not import local presets: {error}")),
        }
    }

    Ok(presets.connections)
}

fn read_connections(path: &Path) -> Result<Option<ConnectionsFile>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Could not read {}: {error}", path.display())),
    };

    toml::from_str(&text).map(Some).map_err(|_| {
        keep_unreadable_copy(path);
        format!(
            "Could not parse {} as connection settings. A copy was kept as .bak.",
            path.display()
        )
    })
}

pub fn save_connections(dirs: &AppDirs, connections: &[Connection]) -> Result<(), String> {
    let file = ConnectionsFile {
        connections: connections.to_vec(),
    };
    write_toml(&dirs.connections_file(), &file)
}

pub fn load_settings(dirs: &AppDirs) -> Settings {
    let mut settings: Settings = read_toml(&dirs.settings_file());
    settings.row_cap = settings.row_cap.clamp(1, MAX_ROW_CAP);
    settings.table_rows = settings.table_rows.clamp(1, MAX_ROW_CAP);
    settings.text_scale = settings.text_scale.clamp(50, 300);
    settings
}

pub fn save_settings(dirs: &AppDirs, settings: &Settings) -> Result<(), String> {
    write_toml(&dirs.settings_file(), settings)
}

pub fn load_state(dirs: &AppDirs) -> SavedState {
    read_toml(&dirs.state_file())
}

pub fn save_state(dirs: &AppDirs, state: &SavedState) -> Result<(), String> {
    write_toml(&dirs.state_file(), state)
}

pub fn load_update_check(dirs: &AppDirs) -> UpdateCheck {
    read_toml(&dirs.update_file())
}

pub fn save_update_check(dirs: &AppDirs, check: &UpdateCheck) -> Result<(), String> {
    write_toml(&dirs.update_file(), check)
}

#[cfg(test)]
pub(crate) struct TestDir(PathBuf);

#[cfg(test)]
impl TestDir {
    pub(crate) fn new() -> Self {
        let root = std::env::temp_dir().join(format!("{APP_ID}-test-{}", new_id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    pub(crate) fn dirs(&self) -> AppDirs {
        AppDirs { root: self.0.clone() }
    }
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_neon_url() {
        let parsed = parse_connection_url(
            "postgresql://neondb_owner:p%40ss@ep-cool-name-123456-pooler.us-east-2.aws.neon.tech/neondb?sslmode=require",
        )
        .unwrap();
        assert_eq!(parsed.engine, Engine::Postgres);
        assert_eq!(parsed.host, "ep-cool-name-123456-pooler.us-east-2.aws.neon.tech");
        assert_eq!(parsed.port, 5432);
        assert_eq!(parsed.user, "neondb_owner");
        assert_eq!(parsed.password.as_deref(), Some("p@ss"));
        assert_eq!(parsed.database, "neondb");
        assert_eq!(parsed.tls_mode, TlsMode::Verify);
    }

    #[test]
    fn parses_mysql_url() {
        let parsed = parse_connection_url("mysql://root:pw@db.example.com:3307/app?ssl-mode=DISABLED").unwrap();
        assert_eq!(parsed.engine, Engine::MySql);
        assert_eq!(parsed.port, 3307);
        assert_eq!(parsed.tls_mode, TlsMode::Off);
    }

    #[test]
    fn ipv6_hosts_connect_without_brackets_and_show_with_them() {
        let host = parse_connection_url("postgres://u@[::1]:5433/db").unwrap().host;

        // Both the pasted form and a bare address, as saved by hand.
        for host in [host.as_str(), "::1"] {
            let connection = Connection {
                host: host.into(),
                port: 5433,
                ..Default::default()
            };
            assert_eq!(connection.host_name(), "::1");
            assert_eq!(connection.address(), "[::1]:5433");
        }
    }

    #[test]
    fn keeps_a_copy_of_files_it_cannot_parse() {
        let temp = TestDir::new();
        let dirs = temp.dirs();
        fs::write(dirs.state_file(), "tabs = [ my unsaved work").unwrap();
        fs::write(dirs.connections_file(), "not toml").unwrap();
        assert_eq!(load_state(&dirs), SavedState::default());
        assert!(load_connections(&dirs).is_err());
        save_state(&dirs, &SavedState::default()).unwrap();
        save_connections(&dirs, &[]).unwrap();
        assert_eq!(
            fs::read_to_string(dirs.root.join("state.toml.bak")).unwrap(),
            "tabs = [ my unsaved work"
        );
        assert_eq!(
            fs::read_to_string(dirs.root.join("connections.toml.bak")).unwrap(),
            "not toml"
        );
    }

    #[test]
    fn refuses_unknown_scheme() {
        assert!(parse_connection_url("ftp://x/y").is_err());
    }

    #[test]
    fn trust_cert_only_on_local() {
        let mut connection = Connection {
            name: "x".into(),
            env: EnvTag::Staging,
            ..Default::default()
        };
        connection.tls.trust_server_cert = true;
        assert!(connection.validate().is_err());
        connection.env = EnvTag::Local;
        assert!(connection.validate().is_ok());
    }

    #[test]
    fn reads_what_version_0_3_0_wrote() {
        let temp = TestDir::new();
        let dirs = temp.dirs();
        fs::create_dir_all(&dirs.root).unwrap();
        let connections = r#"[[connections]]
id = "a1"
name = "Shop"
engine = "SqlServer"
host = "db.example"
port = 1433
database = "shop"
user = "reader"
env = "Prod"
read_only = true
probe_port = false
probe_hint = "Start the tunnel"
enabled = true

[connections.tls]
mode = "Verify"
trust_server_cert = false
ca_file = "rds"
cert_hostname = ""
"#;
        let settings = r#"theme = "Dark"
row_cap = 5000
table_rows = 250
text_scale = 125
check_updates = false
last_connection = "a1"
last_database = "shop"
"#;
        let state = r#"active_tab = 1

[[tabs]]
title = "query 1"
sql = """
SELECT 'Zoë'
FROM birds"""
connection = "a1"
database = "shop"

[[tabs]]
title = "query 2"
sql = ""
"#;
        fs::write(dirs.connections_file(), connections).unwrap();
        fs::write(dirs.settings_file(), settings).unwrap();
        fs::write(dirs.state_file(), state).unwrap();

        // Also after this version wrote them again.
        for _ in 0..2 {
            let found = load_connections(&dirs).unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!((found[0].id.as_str(), found[0].engine), ("a1", Engine::SqlServer));
            assert!(found[0].read_only && found[0].env == EnvTag::Prod);
            assert_eq!(found[0].tls.ca_file, "rds");
            assert_eq!(found[0].probe_hint, "Start the tunnel");

            let own = load_settings(&dirs);
            assert_eq!((own.theme, own.row_cap, own.table_rows), (ThemeChoice::Dark, 5000, 250));
            assert_eq!((own.text_scale, own.check_updates), (125, false));
            assert_eq!(own.last_database.as_deref(), Some("shop"));

            let tabs = load_state(&dirs);
            assert_eq!((tabs.active_tab, tabs.tabs.len()), (1, 2));
            assert_eq!(tabs.tabs[0].sql, "SELECT 'Zoë'\nFROM birds");
            assert_eq!(tabs.tabs[0].connection.as_deref(), Some("a1"));
            assert!(tabs.tabs.iter().all(|tab| tab.file.is_none()));

            save_connections(&dirs, &found).unwrap();
            save_settings(&dirs, &own).unwrap();
            save_state(&dirs, &tabs).unwrap();
        }
    }

    #[test]
    fn migrates_files_without_replacing_new_settings() {
        let temp = TestDir::new();
        let root = temp.dirs().root;
        let legacy = root.join("jb-db-browser");
        let dirs = AppDirs {
            root: root.join(APP_ID),
        };
        fs::create_dir_all(legacy.join("history")).unwrap();
        fs::create_dir_all(legacy.join("data")).unwrap();
        fs::create_dir(&dirs.root).unwrap();

        for name in ["connections.toml", "settings.toml", "state.toml"] {
            fs::write(legacy.join(name), name).unwrap();
        }
        fs::write(legacy.join("history").join("local.jsonl"), "history").unwrap();
        fs::write(legacy.join("data").join("app.ron"), "window state").unwrap();
        fs::write(dirs.settings_file(), "new settings").unwrap();

        dirs.migrate_default().unwrap();
        dirs.migrate_default().unwrap();

        assert_eq!(fs::read_to_string(dirs.settings_file()).unwrap(), "new settings");
        assert_eq!(
            fs::read_to_string(legacy.join("settings.toml")).unwrap(),
            "settings.toml"
        );
        assert_eq!(fs::read_to_string(dirs.connections_file()).unwrap(), "connections.toml");
        assert_eq!(fs::read_to_string(dirs.state_file()).unwrap(), "state.toml");
        assert_eq!(fs::read_to_string(dirs.history_file("local")).unwrap(), "history");
        assert_eq!(fs::read_to_string(dirs.window_state()).unwrap(), "window state");
        assert!(!legacy.join("connections.toml").exists());
        assert!(!legacy.join("state.toml").exists());
        assert!(!legacy.join("history").join("local.jsonl").exists());
        assert!(!legacy.join("data").join("app.ron").exists());
    }

    #[test]
    fn prefers_sqldesk_files_and_migrates_jb_db_browser_fallbacks() {
        let temp = TestDir::new();
        let root = temp.dirs().root;
        let sqldesk = root.join("sqldesk");
        let jb_browser = root.join("jb-db-browser");
        let dirs = AppDirs {
            root: root.join(APP_ID),
        };
        fs::create_dir_all(sqldesk.join("history")).unwrap();
        fs::create_dir_all(jb_browser.join("history")).unwrap();
        fs::write(sqldesk.join("connections.toml"), "SqlDesk connections").unwrap();
        fs::write(jb_browser.join("connections.toml"), "JB DB Browser connections").unwrap();
        fs::write(jb_browser.join("presets.toml"), "local presets").unwrap();
        fs::write(sqldesk.join("history").join("local.jsonl"), "SqlDesk history").unwrap();
        fs::write(jb_browser.join("history").join("local.jsonl"), "older history").unwrap();
        fs::write(jb_browser.join("history").join("remote.jsonl"), "remote history").unwrap();

        dirs.migrate_default().unwrap();

        assert_eq!(
            fs::read_to_string(dirs.connections_file()).unwrap(),
            "SqlDesk connections"
        );
        assert_eq!(
            fs::read_to_string(jb_browser.join("connections.toml")).unwrap(),
            "JB DB Browser connections"
        );
        assert_eq!(fs::read_to_string(dirs.presets_file()).unwrap(), "local presets");
        assert_eq!(
            fs::read_to_string(dirs.history_file("local")).unwrap(),
            "SqlDesk history"
        );
        assert_eq!(
            fs::read_to_string(dirs.history_file("remote")).unwrap(),
            "remote history"
        );
    }

    #[test]
    fn imports_optional_presets_once_and_protects_prod() {
        let temp = TestDir::new();
        let dirs = temp.dirs();
        assert!(load_connections(&dirs).unwrap().is_empty());
        assert!(!dirs.connections_file().exists());

        fs::write(
            dirs.presets_file(),
            r#"
[[connections]]
id = "production"
name = "Production"
env = "Prod"
read_only = false

[[connections]]
id = "local"
name = "Local"
env = "Local"
"#,
        )
        .unwrap();
        let mut saved = load_connections(&dirs).unwrap();
        assert!(saved[0].read_only);
        assert!(!saved[1].read_only);

        saved[0].read_only = false;
        saved.remove(1);
        save_connections(&dirs, &saved).unwrap();
        assert_eq!(load_connections(&dirs).unwrap(), saved);

        save_connections(&dirs, &[]).unwrap();
        assert!(load_connections(&dirs).unwrap().is_empty());
    }

    #[test]
    fn quotes_names_per_engine() {
        assert_eq!(Engine::SqlServer.quote_ident("a]b"), "[a]]b]");
        assert_eq!(Engine::Postgres.quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(Engine::MySql.quote_ident("a`b"), "`a``b`");
    }
}
