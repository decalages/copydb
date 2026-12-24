//! Saved connections, jobs and run history.
//!
//! Passwords never go into these files; they live in the system keychain.

use std::{
    collections::BTreeMap,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail, ensure};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{program::CONFIG_FOLDER, schedule::Schedule};

const KEYCHAIN_SERVICE: &str = "copydb";
/// Kept for each job, so that a frequent one cannot push out the others.
const HISTORY_LIMIT: usize = 50;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tls {
    #[default]
    Off,
    /// Encrypted, but the server's certificate is not checked.
    Unverified,
    Verified,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SshTunnel {
    /// A host name or an alias from `~/.ssh/config`.
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub identity_file: Option<String>,
}

/// A server, and the database to use there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    pub id: Uuid,
    pub name: String,
    /// As seen from the SSH server when a tunnel is used.
    pub host: String,
    pub port: u16,
    pub user: String,
    /// When empty, each job chooses one of the server's databases.
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub tls: Tls,
    #[serde(default)]
    pub ssh: Option<SshTunnel>,
    /// Whether jobs may replace tables here. Off unless turned on explicitly,
    /// so a production database cannot be picked as a destination by mistake.
    #[serde(default)]
    pub writable: bool,
}

impl Connection {
    pub fn address(&self) -> String {
        let mut address = format!("{}@{}:{}", self.user, self.host, self.port);
        if !self.database.is_empty() {
            address += &format!("/{}", self.database);
        }
        if let Some(ssh) = &self.ssh {
            address += &format!(" via {}", ssh.host);
        }
        address
    }

    /// This connection with the database a job uses, given the job's own choice.
    pub fn with_database(&self, chosen: Option<&str>) -> Result<Self> {
        let database = match chosen {
            // The job may come from another computer, where this was different.
            Some(chosen) if !self.database.is_empty() && self.database != chosen => bail!(
                "the job uses the database “{chosen}”, but the connection “{}” is limited to “{}”",
                self.name,
                self.database
            ),
            Some(chosen) => chosen,
            None => &self.database,
        };
        ensure!(!database.is_empty(), "choose a database in the job, as the connection “{}” has none", self.name);
        Ok(Self { database: database.into(), ..self.clone() })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableMode {
    Full,
    StructureOnly,
    Skip,
}

/// Where a job puts the tables. Written as a bare id for a connection, the only
/// kind there was at first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Destination {
    Connection(Uuid),
    Folder(BackupFolder),
}

impl Destination {
    pub fn connection(&self) -> Option<Uuid> {
        match self {
            Destination::Connection(id) => Some(*id),
            Destination::Folder(_) => None,
        }
    }
}

/// Every run adds a zip file here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BackupFolder {
    pub path: PathBuf,
    /// How many of the job's backups to keep. `None` keeps them all.
    #[serde(default)]
    pub keep: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: Uuid,
    pub name: String,
    pub source: Uuid,
    /// Set when the connection leaves the choice to the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_database: Option<String>,
    pub destination: Destination,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_database: Option<String>,
    #[serde(default)]
    pub tables: BTreeMap<String, TableMode>,
    /// Copy tables that are not listed in `tables`, such as ones created on
    /// the source after the job was set up.
    #[serde(default)]
    pub include_new_tables: bool,
    #[serde(default)]
    pub schedule: Schedule,
    /// When the schedule last changed. Runs are due from this moment on.
    pub scheduled_since: DateTime<Local>,
}

impl Job {
    pub fn mode_for(&self, table: &str) -> TableMode {
        self.tables.get(table).copied().unwrap_or(if self.include_new_tables {
            TableMode::Full
        } else {
            TableMode::Skip
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Manual,
    Schedule,
    CommandLine,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    Failed(String),
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub job: Uuid,
    pub trigger: Trigger,
    pub started: DateTime<Local>,
    pub finished: DateTime<Local>,
    pub outcome: Outcome,
    pub tables: usize,
    pub rows: u64,
    #[serde(default)]
    pub warnings: Vec<String>,
    /// The backup that was made, if the job makes them.
    #[serde(default)]
    pub file: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Updates {
    Off,
    /// Look for them, and let the user decide.
    #[default]
    Notify,
    Install,
}

/// How the app behaves on this computer. Not part of an export.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Whether there is an icon in the menu bar or notification area.
    pub tray: bool,
    pub updates: Updates,
}

impl Default for Settings {
    fn default() -> Self {
        Self { tray: true, updates: Updates::default() }
    }
}

impl Settings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Settings::is_default")]
    pub settings: Settings,
    #[serde(default)]
    pub connections: Vec<Connection>,
    #[serde(default)]
    pub jobs: Vec<Job>,
}

impl Config {
    pub fn connection(&self, id: Uuid) -> Option<&Connection> {
        self.connections.iter().find(|c| c.id == id)
    }

    pub fn job(&self, id: Uuid) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    /// Adds the connection, or replaces the one with the same id. Jobs never
    /// move to another database because a connection stops or starts naming one.
    pub fn save_connection(&mut self, connection: Connection) -> Result<()> {
        let id = connection.id;
        let previous = self.connection(id).map(|c| c.database.clone()).unwrap_or_default();
        for job in &mut self.jobs {
            let is_destination = job.destination.connection() == Some(id);
            ensure!(connection.writable || !is_destination, "The job “{}” copies into this connection.", job.name);
            let choices =
                [(job.source == id, &mut job.source_database), (is_destination, &mut job.destination_database)];
            for (_, chosen) in choices.into_iter().filter(|(uses, _)| *uses) {
                if connection.database.is_empty() {
                    if chosen.is_none() && !previous.is_empty() {
                        *chosen = Some(previous.clone());
                    }
                } else if let Some(chosen) = chosen.take()
                    && chosen != connection.database
                {
                    bail!("The job “{}” uses the database “{chosen}” of this connection.", job.name);
                }
            }
        }
        match self.connections.iter_mut().find(|existing| existing.id == id) {
            Some(existing) => *existing = connection,
            None => self.connections.push(connection),
        }
        Ok(())
    }
}

/// The folder holding `config.json` and `history.json`.
#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// `COPYDB_CONFIG_DIR` overrides the default location.
    pub fn open_default() -> Result<Self> {
        let dir = match std::env::var_os(CONFIG_FOLDER) {
            Some(dir) => PathBuf::from(dir),
            None => dirs::config_dir().context("no configuration folder on this system")?.join("copydb"),
        };
        Self::open(dir)
    }

    pub fn open(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        Ok(Self { dir })
    }

    pub fn folder(&self) -> &Path {
        &self.dir
    }

    pub fn load_config(&self) -> Result<Config> {
        read_json(&self.dir.join("config.json"))
    }

    pub fn save_config(&self, config: &Config) -> Result<()> {
        write_json(&self.dir.join("config.json"), config)
    }

    /// Oldest first.
    pub fn load_history(&self) -> Result<Vec<RunRecord>> {
        read_json(&self.dir.join("history.json"))
    }

    /// Re-reads the file first, because the command line may have added runs
    /// while the app was open.
    pub fn append_history(&self, record: RunRecord) -> Result<Vec<RunRecord>> {
        let mut history = self.load_history()?;
        let job = record.job;
        history.push(record);
        let mut excess = history.iter().filter(|r| r.job == job).count().saturating_sub(HISTORY_LIMIT);
        history.retain(|record| {
            let remove = record.job == job && excess > 0;
            excess -= usize::from(remove);
            !remove
        });
        write_json(&self.dir.join("history.json"), &history)?;
        Ok(history)
    }
}

/// A missing file is an empty value; an unreadable one is an error, so that it
/// is never overwritten with defaults.
fn read_json<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("cannot read {}", path.display()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Writes a sibling file and renames it, so a crash cannot truncate the original.
pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let write = || -> Result<()> {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(value)?)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        Ok(())
    };
    write().with_context(|| format!("cannot write {}", path.display()))
}

/// Returns `None` when the connection has no saved password.
pub fn load_password(connection: Uuid) -> Result<Option<String>> {
    match keyring::Entry::new(KEYCHAIN_SERVICE, &connection.to_string())?.get_password() {
        Ok(password) => Ok(Some(password)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(error).context("cannot read the password from the keychain"),
    }
}

/// An empty password removes the saved one.
pub fn save_password(connection: Uuid, password: &str) -> Result<()> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, &connection.to_string())?;
    if !password.is_empty() {
        return entry.set_password(password).context("cannot save the password in the keychain");
    }
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(error).context("cannot remove the password from the keychain"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_store() -> Store {
        Store::open(std::env::temp_dir().join(format!("copydb-test-{}", Uuid::new_v4()))).unwrap()
    }

    fn record(job: Uuid) -> RunRecord {
        RunRecord {
            job,
            trigger: Trigger::Manual,
            started: Local::now(),
            finished: Local::now(),
            outcome: Outcome::Succeeded,
            tables: 1,
            rows: 1,
            warnings: Vec::new(),
            file: None,
        }
    }

    #[test]
    fn a_frequent_job_keeps_the_history_of_others() {
        let store = temporary_store();
        let (rare, frequent) = (Uuid::new_v4(), Uuid::new_v4());
        store.append_history(record(rare)).unwrap();
        for _ in 0..HISTORY_LIMIT + 5 {
            store.append_history(record(frequent)).unwrap();
        }
        let history = store.load_history().unwrap();
        assert_eq!(history.iter().filter(|r| r.job == rare).count(), 1);
        assert_eq!(history.iter().filter(|r| r.job == frequent).count(), HISTORY_LIMIT);
        fs::remove_dir_all(store.dir).unwrap();
    }

    #[test]
    fn reads_jobs_saved_before_backups_existed() {
        let id = Uuid::new_v4();
        let job = format!(
            r#"{{"id":"{id}","name":"a","source":"{id}","destination":"{id}",
                "scheduled_since":"2026-12-23T07:00:00+01:00"}}"#
        );
        let job: Job = serde_json::from_str(&job).unwrap();
        assert_eq!(job.destination, Destination::Connection(id));

        let folder = Destination::Folder(BackupFolder { path: "/backups".into(), keep: Some(3) });
        let text = serde_json::to_string(&folder).unwrap();
        assert_eq!(serde_json::from_str::<Destination>(&text).unwrap(), folder);
    }

    #[test]
    fn jobs_keep_their_database_when_a_connection_changes() {
        let connection = |database: &str| Connection {
            id: Uuid::from_u128(1),
            name: "Dev".into(),
            host: "localhost".into(),
            port: 3306,
            user: "u".into(),
            database: database.into(),
            tls: Tls::Off,
            ssh: None,
            writable: true,
        };
        let id = connection("").id;
        let job = Job {
            id,
            name: "a".into(),
            source: Uuid::from_u128(2),
            source_database: None,
            destination: Destination::Connection(id),
            destination_database: None,
            tables: BTreeMap::new(),
            include_new_tables: true,
            schedule: Schedule::Manual,
            scheduled_since: Local::now(),
        };
        let mut config = Config { connections: vec![connection("shop")], jobs: vec![job], ..Default::default() };
        let database = |config: &Config| {
            let job = &config.jobs[0];
            assert_eq!(job.source_database, None);
            config.connections[0].with_database(job.destination_database.as_deref()).unwrap().database
        };

        config.save_connection(connection("")).unwrap();
        assert_eq!(database(&config), "shop");
        assert!(config.clone().save_connection(connection("other")).is_err());
        config.save_connection(connection("shop")).unwrap();
        assert_eq!(config.jobs[0].destination_database, None);
        config.save_connection(connection("other")).unwrap();
        assert_eq!(database(&config), "other");
        assert!(config.save_connection(Connection { writable: false, ..connection("other") }).is_err());

        assert!(connection("").with_database(None).is_err());
        assert!(connection("shop").with_database(Some("other")).is_err());
        assert_eq!(connection("").address(), "u@localhost:3306");
    }

    #[test]
    fn an_unreadable_file_is_an_error() {
        let store = temporary_store();
        fs::write(store.dir.join("config.json"), "{ broken").unwrap();
        assert!(store.load_config().is_err());
        fs::remove_dir_all(store.dir).unwrap();
    }

    #[test]
    #[ignore = "uses the real keychain"]
    fn stores_passwords_in_the_keychain() {
        let id = Uuid::new_v4();
        save_password(id, "pässword '1").unwrap();
        let loaded = load_password(id);
        save_password(id, "").unwrap();
        assert_eq!(loaded.unwrap().as_deref(), Some("pässword '1"));
        assert_eq!(load_password(id).unwrap(), None);
    }
}
