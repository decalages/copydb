//! Exporting connections and jobs, and importing them back or from other
//! database clients.
//!
//! The kind of file is recognised by its content. Passwords are never
//! exported, and only HeidiSQL keeps them where they can be imported.

use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail, ensure};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    backup::file_stem,
    config::{Config, Connection, Job, Settings, SshTunnel, Tls, write_json},
};

const MAX_FILE_BYTES: u64 = 50_000_000;
const HEIDI_SEPARATOR: &str = "<|||>";

#[derive(Serialize, Deserialize)]
struct Export {
    copydb_export: u32,
    #[serde(flatten)]
    config: Config,
}

pub fn export(config: &Config, path: &Path) -> Result<()> {
    let config = Config { settings: Settings::default(), ..config.clone() };
    write_json(path, &Export { copydb_export: 1, config })
}

/// What a file offers to import.
#[derive(Debug, Default)]
pub struct Contents {
    pub connections: Vec<Candidate>,
    pub jobs: Vec<Job>,
    /// MySQL connections that Copydb has no equivalent for, with the reason.
    pub skipped: Vec<String>,
}

#[derive(Debug)]
pub struct Candidate {
    pub connection: Connection,
    pub password: Option<String>,
    /// What is left to do before the connection works.
    pub notes: Vec<String>,
    folder: String,
}

/// The clients whose saved connections are on this computer.
pub fn installed_clients() -> Vec<(&'static str, PathBuf)> {
    let mut places = Vec::new();
    if let (Some(home), Some(data)) = (dirs::home_dir(), dirs::data_dir()) {
        let dbeaver = "DBeaverData/workspace6/General/.dbeaver/data-sources.json";
        places.push(("HeidiSQL", home.join(".config/heidisql/settings.json")));
        if cfg!(target_os = "macos") {
            let ace = "Library/Containers/com.sequel-ace.sequel-ace/Data/Library/Application Support/Sequel Ace";
            places.push(("Sequel Ace", home.join(ace).join("Data/Favorites.plist")));
            places.push(("Sequel Pro", data.join("Sequel Pro/Data/Favorites.plist")));
            places.push(("TablePlus", data.join("com.tinyapp.TablePlus/Data/Connections.plist")));
            places.push(("TablePlus (Setapp)", data.join("com.tinyapp.TablePlus-setapp/Data/Connections.plist")));
            places.push(("DBeaver", home.join("Library").join(dbeaver)));
        } else {
            places.push(("DBeaver", data.join(dbeaver)));
        }
        places.push(("MySQL Workbench", if cfg!(target_os = "linux") {
            home.join(".mysql/workbench/connections.xml")
        } else {
            data.join("MySQL/Workbench/connections.xml")
        }));
    }
    places.retain(|(_, path)| path.is_file());
    places
}

pub fn read(path: &Path) -> Result<Contents> {
    let read = || -> Result<Contents> {
        let mut file = File::open(path)?;
        ensure!(file.metadata()?.len() <= MAX_FILE_BYTES, "it is too large to be a list of connections");
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if bytes.starts_with(b"PK") {
            bytes = dbeaver_project(&bytes)?;
        }
        parse(&bytes)
    };
    let mut contents = read().with_context(|| format!("cannot import {}", path.display()))?;
    contents.name_by_folder();
    Ok(contents)
}

/// Adds what is not there yet. Names are made unique.
pub fn add(config: &mut Config, connections: Vec<Connection>, jobs: Vec<Job>) -> Result<()> {
    for mut connection in connections {
        if config.connection(connection.id).is_none() {
            let taken: Vec<_> = config.connections.iter().map(|c| c.name.to_lowercase()).collect();
            connection.name = unique(&connection.name, |name| taken.contains(&name.to_lowercase()));
            config.connections.push(connection);
        }
    }
    for mut job in jobs {
        if config.job(job.id).is_some() {
            continue;
        }
        let missing = || format!("the job “{}” uses a connection that is not in the file", job.name);
        config.connection(job.source).with_context(missing)?;
        if let Some(id) = job.destination.connection() {
            let destination = config.connection(id).with_context(missing)?;
            ensure!(
                destination.writable,
                "the job “{}” replaces tables in “{}”, which does not allow it",
                job.name,
                destination.name
            );
        }
        // Backups are recognised by the job's name as a file name.
        let stem = |name: &str| file_stem(name).to_lowercase();
        let taken: Vec<_> = config.jobs.iter().map(|j| stem(&j.name)).collect();
        job.name = unique(&job.name, |name| taken.contains(&stem(name)));
        // Runs from before the import are not due here.
        job.scheduled_since = Local::now();
        config.jobs.push(job);
    }
    Ok(())
}

/// Whether both reach the same database in the same way.
pub fn is_same(a: &Connection, b: &Connection) -> bool {
    let ssh = |c: &Connection| c.ssh.as_ref().map(|ssh| (ssh.host.clone(), ssh.port.unwrap_or(22), ssh.user.clone()));
    a.id == b.id
        || (a.host == b.host && a.port == b.port && a.user == b.user && a.database == b.database && ssh(a) == ssh(b))
}

fn unique(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.into();
    }
    (2..).map(|n| format!("{name} {n}")).find(|name| !taken(name)).unwrap()
}

impl Contents {
    /// Tells apart connections that only differ by the folder they are in.
    fn name_by_folder(&mut self) {
        let mut uses: HashMap<String, usize> = HashMap::new();
        for candidate in &self.connections {
            *uses.entry(candidate.connection.name.clone()).or_default() += 1;
        }
        for candidate in &mut self.connections {
            if uses[&candidate.connection.name] > 1 && !candidate.folder.is_empty() {
                candidate.connection.name = format!("{} ({})", candidate.connection.name, candidate.folder);
            }
        }
    }

    fn skip(&mut self, name: &str, reason: &str) {
        self.skipped.push(format!("{name}: {reason}"));
    }
}

fn parse(bytes: &[u8]) -> Result<Contents> {
    const UNKNOWN: &str = "its format is not supported";
    let start = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if start.starts_with(b"bplist") {
        return property_list(plist::from_bytes(start)?);
    }
    let text = std::str::from_utf8(start).ok().context(UNKNOWN)?.trim_start();
    if text.starts_with('{') {
        let json: Value = serde_json::from_str(text)?;
        if json.get("copydb_export").is_some() {
            return copydb(json);
        }
        if let Some(servers) = json.get("Servers").and_then(Value::as_object) {
            let mut sessions = BTreeMap::new();
            heidi_folder(servers, "", &mut sessions);
            return Ok(heidi(sessions));
        }
        if let Some(connections) = json.get("connections").and_then(Value::as_object) {
            return Ok(dbeaver(connections));
        }
    } else if text.contains("<plist") {
        return property_list(plist::from_bytes(text.as_bytes())?);
    } else if text.contains("db.mgmt.Connection") {
        return workbench(text);
    } else if text.contains(HEIDI_SEPARATOR) {
        return Ok(heidi(heidi_export(text)));
    }
    bail!(UNKNOWN)
}

fn copydb(json: Value) -> Result<Contents> {
    let version = json["copydb_export"].as_u64().unwrap_or(0);
    ensure!(version == 1, "it was exported by a newer version of Copydb");
    let export: Export = serde_json::from_value(json)?;
    let connections = export.config.connections.into_iter().map(|connection| Candidate {
        connection,
        password: None,
        notes: vec!["Enter its password after importing".into()],
        folder: String::new(),
    });
    Ok(Contents { connections: connections.collect(), jobs: export.config.jobs, skipped: Vec::new() })
}

/// The fields as other clients save them: text, and empty when not set.
#[derive(Default)]
struct Fields {
    name: String,
    folder: String,
    host: String,
    port: String,
    user: String,
    database: String,
    tls: Tls,
    ssh: Option<SshFields>,
    password: Option<String>,
    /// Whether the client had a password that cannot be read.
    password_missing: bool,
}

#[derive(Default)]
struct SshFields {
    host: String,
    port: String,
    user: String,
    key: String,
}

impl Fields {
    fn candidate(self) -> Candidate {
        let some = |text: &str| Some(text.trim().to_string()).filter(|text| !text.is_empty());
        let mut notes = Vec::new();
        if self.user.trim().is_empty() {
            notes.push("Enter its user after importing".into());
        }
        if self.password_missing {
            notes.push("Enter its password after importing".into());
        }
        let ssh = self.ssh.map(|ssh| {
            if ssh.key.to_lowercase().ends_with(".ppk") {
                notes.push("Its PuTTY key (.ppk) must be converted to an OpenSSH key".into());
            }
            SshTunnel {
                host: ssh.host.trim().into(),
                port: ssh.port.trim().parse().ok().filter(|port| *port > 0),
                user: some(&ssh.user),
                identity_file: some(&ssh.key),
            }
        });
        let host = some(&self.host).unwrap_or_else(|| "127.0.0.1".into());
        Candidate {
            connection: Connection {
                id: Uuid::new_v4(),
                name: some(&self.name).unwrap_or_else(|| host.clone()),
                host,
                port: self.port.trim().parse().ok().filter(|port| *port > 0).unwrap_or(3306),
                user: self.user.trim().into(),
                database: self.database.trim().into(),
                tls: self.tls,
                ssh,
                // Always decided in Copydb itself.
                writable: false,
            },
            password: self.password.filter(|password| !password.is_empty()),
            notes,
            folder: self.folder,
        }
    }
}

// HeidiSQL

type Session = BTreeMap<String, String>;

/// The text file written by "Export settings file", also used by the portable
/// version: `Servers\Folder\Session\Host<|||>1<|||>127.0.0.1`.
fn heidi_export(text: &str) -> BTreeMap<String, Session> {
    let mut sessions: BTreeMap<String, Session> = BTreeMap::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split(HEIDI_SEPARATOR).collect();
        if let [path, _, value] = parts[..]
            && let Some((session, key)) = path.strip_prefix("Servers\\").and_then(|path| path.rsplit_once('\\'))
        {
            let session = session.replace('\\', "/");
            sessions.entry(session).or_default().insert(key.into(), value.into());
        }
    }
    sessions
}

/// The JSON file of the macOS and Linux versions, where folders are nested.
fn heidi_folder(folder: &serde_json::Map<String, Value>, path: &str, sessions: &mut BTreeMap<String, Session>) {
    for (name, value) in folder {
        let Some(entries) = value.as_object() else { continue };
        let path = if path.is_empty() { name.clone() } else { format!("{path}/{name}") };
        if entries.contains_key("Host") {
            let text = |value: &Value| match value {
                Value::String(text) => text.clone(),
                Value::Bool(value) => u8::from(*value).to_string(),
                value => value.to_string(),
            };
            sessions.insert(path, entries.iter().map(|(key, value)| (key.clone(), text(value))).collect());
        } else {
            heidi_folder(entries, &path, sessions);
        }
    }
}

fn heidi(sessions: BTreeMap<String, Session>) -> Contents {
    let mut contents = Contents::default();
    for (path, session) in sessions {
        // Folders, and settings kept for each table.
        if !session.contains_key("Host") {
            continue;
        }
        let get = |key: &str| session.get(key).map(String::as_str).unwrap_or_default();
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", &path));
        let kind = get("NetType");
        match kind {
            "" | "0" | "2" | "16" => {}
            "1" => {
                contents.skip(name, "it uses a named pipe or socket");
                continue;
            }
            // Other database systems.
            _ => continue,
        }
        let tunnel = match get("SSHtunnelActive") {
            "" | "-1" => kind == "2",
            active => active != "0",
        };
        let ssh = tunnel.then(|| SshFields {
            // Without a tunnel host, HeidiSQL connects to the database host.
            host: [get("SSHtunnelHost"), get("Host")].into_iter().find(|h| !h.trim().is_empty()).unwrap_or("").into(),
            port: get("SSHtunnelHostPort").into(),
            user: get("SSHtunnelUser").into(),
            key: get("SSHtunnelPrivateKey").into(),
        });
        let tls = match (get("SSL_Active"), get("SSL_Verification")) {
            ("" | "0", _) => Tls::Off,
            (_, "0") => Tls::Unverified,
            _ => Tls::Verified,
        };
        let stored = get("Password");
        let password = heidi_password(stored);
        let databases: Vec<&str> = get("Databases").split(';').map(str::trim).filter(|d| !d.is_empty()).collect();
        // A Copydb connection is for one database.
        for database in if databases.is_empty() { vec![""] } else { databases.clone() } {
            contents.connections.push(
                Fields {
                    name: if databases.len() > 1 { format!("{name}, {database}") } else { name.into() },
                    folder: folder.into(),
                    host: get("Host").into(),
                    port: get("Port").into(),
                    user: get("User").into(),
                    database: database.into(),
                    tls,
                    ssh: ssh.as_ref().map(|ssh| SshFields {
                        host: ssh.host.clone(),
                        port: ssh.port.clone(),
                        user: ssh.user.clone(),
                        key: ssh.key.clone(),
                    }),
                    password_missing: !stored.is_empty() && password.is_none(),
                    password: password.clone(),
                }
                .candidate(),
            );
        }
    }
    contents
}

/// HeidiSQL shifts each character by the last digit. A final 0 marks the
/// variant with four hexadecimal digits for each character instead of two.
fn heidi_password(stored: &str) -> Option<String> {
    let wide = stored.strip_suffix('0');
    let (digits, width, modulus) = match wide {
        Some(rest) => (rest, 4, 65536),
        None => (stored, 2, 255),
    };
    let shift = i32::try_from(digits.chars().last()?.to_digit(10)?).ok()?;
    let digits = &digits[..digits.len() - 1];
    if !digits.is_ascii() || !digits.len().is_multiple_of(width) {
        return None;
    }
    let mut units = Vec::new();
    for digits in digits.as_bytes().chunks(width) {
        let code = i32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()? - shift;
        units.push(u16::try_from(if code < 0 { code + modulus } else { code }).ok()?);
    }
    String::from_utf16(&units).ok()
}

// Sequel Ace, Sequel Pro and TablePlus

fn property_list(value: plist::Value) -> Result<Contents> {
    let mut contents = Contents::default();
    if let Some(connections) = value.as_array() {
        ensure!(
            connections.iter().all(|c| c.as_dictionary().is_some_and(|c| c.contains_key("DatabaseHost"))),
            "its format is not supported"
        );
        for connection in connections.iter().filter_map(plist::Value::as_dictionary) {
            table_plus(connection, &mut contents);
        }
        return Ok(contents);
    }
    let root = value.as_dictionary().context("its format is not supported")?;
    // The favorites themselves, or the file written by "Export".
    let favorites = root
        .get("Favorites Root")
        .and_then(|root| root.as_dictionary()?.get("Children"))
        .or_else(|| root.get("SPConnectionFavorites"))
        .and_then(plist::Value::as_array)
        .context("its format is not supported")?;
    sequel(favorites, "", &mut contents);
    Ok(contents)
}

/// Numbers and text alike, as the clients are not consistent.
fn plist_text(dictionary: &plist::Dictionary, key: &str) -> String {
    match dictionary.get(key) {
        Some(plist::Value::String(text)) => text.clone(),
        Some(plist::Value::Integer(number)) => number.to_string(),
        Some(plist::Value::Boolean(value)) => u8::from(*value).to_string(),
        _ => String::new(),
    }
}

fn is_on(text: &str) -> bool {
    !matches!(text, "" | "0")
}

fn sequel(favorites: &[plist::Value], folder: &str, contents: &mut Contents) {
    for favorite in favorites.iter().filter_map(plist::Value::as_dictionary) {
        let get = |key: &str| plist_text(favorite, key);
        if let Some(children) = favorite.get("Children").and_then(plist::Value::as_array) {
            let name = get("Name");
            sequel(children, &if folder.is_empty() { name } else { format!("{folder}/{name}") }, contents);
            continue;
        }
        let name = get("name");
        let ssh = match get("type").as_str() {
            "" | "0" => None,
            "1" => {
                contents.skip(&name, "it uses a socket");
                continue;
            }
            "2" => Some(SshFields {
                host: get("sshHost"),
                port: get("sshPort"),
                user: get("sshUser"),
                key: if is_on(&get("sshKeyLocationEnabled")) { get("sshKeyLocation") } else { String::new() },
            }),
            _ => {
                contents.skip(&name, "its way of signing in is not supported");
                continue;
            }
        };
        contents.connections.push(
            Fields {
                name,
                folder: folder.into(),
                host: get("host"),
                port: get("port"),
                user: get("user"),
                database: get("database"),
                tls: match (is_on(&get("useSSL")), is_on(&get("sslCACertFileLocationEnabled"))) {
                    (false, _) => Tls::Off,
                    (true, false) => Tls::Unverified,
                    (true, true) => Tls::Verified,
                },
                ssh,
                password: None,
                password_missing: true,
            }
            .candidate(),
        );
    }
}

fn table_plus(connection: &plist::Dictionary, contents: &mut Contents) {
    let get = |key: &str| plist_text(connection, key);
    if !matches!(get("Driver").as_str(), "MySQL" | "MariaDB") {
        return;
    }
    let name = get("ConnectionName");
    if is_on(&get("isUseSocket")) {
        return contents.skip(&name, "it uses a socket");
    }
    let mut key_note = None;
    let ssh = is_on(&get("isOverSSH")).then(|| {
        let mut key = String::new();
        if is_on(&get("isUsePrivateKey")) {
            // Usually only the file's name, as TablePlus keeps a copy of the key.
            let saved = get("ServerPrivateKeyName");
            let usual = dirs::home_dir().map(|home| home.join(".ssh").join(&saved));
            if saved.starts_with(['/', '~']) {
                key = saved;
            } else if let Some(usual) = usual.filter(|path| !saved.is_empty() && path.is_file()) {
                key = usual.display().to_string();
            } else {
                key_note = Some("Choose its SSH key after importing, unless it is a default one".to_string());
            }
        }
        SshFields { host: get("ServerAddress"), port: get("ServerPort"), user: get("ServerUser"), key }
    });
    let direct = ssh.is_none() && !matches!(get("DatabaseHost").as_str(), "" | "localhost" | "127.0.0.1" | "::1");
    let mut candidate = Fields {
        name,
        host: get("DatabaseHost"),
        port: get("DatabasePort"),
        user: get("DatabaseUser"),
        database: get("DatabaseName"),
        ssh,
        password_missing: true,
        ..Default::default()
    }
    .candidate();
    candidate.notes.extend(key_note);
    if direct {
        candidate.notes.push("Check its encryption setting after importing".into());
    }
    contents.connections.push(candidate);
}

// DBeaver

/// An exported project (.dbp) is a zip that contains the usual file.
fn dbeaver_project(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let name = archive
        .file_names()
        .filter_map(|name| Some(name.ok()?.into_owned()))
        .find(|name| name.ends_with(".dbeaver/data-sources.json"))
        .context("it contains no connections")?;
    let mut content = Vec::new();
    archive.by_name(&name)?.take(MAX_FILE_BYTES).read_to_end(&mut content)?;
    Ok(content)
}

fn dbeaver(connections: &serde_json::Map<String, Value>) -> Contents {
    let mut contents = Contents::default();
    for connection in connections.values() {
        let text = |value: &Value| match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            _ => String::new(),
        };
        let provider = text(&connection["provider"]).to_lowercase();
        let driver = text(&connection["driver"]).to_lowercase();
        if provider != "mysql" && !driver.contains("mysql") && !driver.contains("mariadb") {
            continue;
        }
        let config = &connection["configuration"];
        let name = text(&connection["name"]);
        if text(&config["host"]).is_empty() {
            contents.skip(&name, "it is described by a URL only");
            continue;
        }
        let handlers = &config["handlers"];
        let enabled = |handler: &Value| handler["enabled"].as_bool() == Some(true);
        let tunnel = &handlers["ssh_tunnel"];
        let ssh = enabled(tunnel).then(|| {
            let properties = &tunnel["properties"];
            SshFields {
                host: text(&properties["host"]),
                port: text(&properties["port"]),
                user: text(&tunnel["user"]),
                key: text(&properties["keyPath"]),
            }
        });
        let certificate = &handlers["mysql_ssl"];
        let tls = if !enabled(certificate) {
            Tls::Off
        } else if text(&certificate["properties"]["ssl.verify.server"]) == "false"
            || certificate["properties"]["ssl.verify.server"].as_bool() == Some(false)
        {
            Tls::Unverified
        } else {
            Tls::Verified
        };
        // User names are encrypted along with the passwords, for the tunnel too.
        let ssh_user_missing = ssh.as_ref().is_some_and(|ssh| ssh.user.is_empty());
        let mut candidate = Fields {
            name,
            folder: text(&connection["folder"]),
            host: text(&config["host"]),
            port: text(&config["port"]),
            user: text(&config["user"]),
            database: text(&config["database"]),
            tls,
            ssh,
            password: None,
            password_missing: true,
        }
        .candidate();
        if ssh_user_missing {
            candidate.notes.push("Enter its SSH user after importing".into());
        }
        contents.connections.push(candidate);
    }
    contents
}

// MySQL Workbench

fn workbench(text: &str) -> Result<Contents> {
    let document = roxmltree::Document::parse(text)?;
    let mut contents = Contents::default();
    let connections =
        document.descendants().filter(|node| node.attribute("struct-name") == Some("db.mgmt.Connection"));
    for connection in connections {
        let get = |parent: roxmltree::Node, key: &str| {
            let child = parent.children().find(|child| child.attribute("key") == Some(key));
            child.and_then(|child| child.text()).unwrap_or_default().to_string()
        };
        let name = get(connection, "name");
        let driver = get(connection, "driver");
        let Some(values) = connection.children().find(|c| c.attribute("key") == Some("parameterValues")) else {
            continue;
        };
        let ssh = match driver.rsplit('.').next().unwrap_or_default() {
            "native" => None,
            "native_sshtun" => {
                let address = get(values, "sshHost");
                let (host, port) = address.rsplit_once(':').unwrap_or((&address, ""));
                Some(SshFields {
                    host: host.into(),
                    port: port.into(),
                    user: get(values, "sshUserName"),
                    key: get(values, "sshKeyFile"),
                })
            }
            _ => {
                contents.skip(&name, "it uses a socket or another way to connect");
                continue;
            }
        };
        contents.connections.push(
            Fields {
                name,
                host: get(values, "hostName"),
                port: get(values, "port"),
                user: get(values, "userName"),
                database: get(values, "schema"),
                // 0 and 1 are "No" and "If available", 2 "Require", then with checks.
                tls: match get(values, "useSSL").as_str() {
                    "" | "0" | "1" => Tls::Off,
                    "2" => Tls::Unverified,
                    _ => Tls::Verified,
                },
                ssh,
                password_missing: true,
                ..Default::default()
            }
            .candidate(),
        );
    }
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{
        config::{BackupFolder, Destination, TableMode},
        schedule::Schedule,
    };

    fn only(contents: &Contents) -> &Candidate {
        assert_eq!(contents.connections.len(), 1, "{contents:?}");
        &contents.connections[0]
    }

    #[test]
    fn reads_heidisql_passwords() {
        assert_eq!(heidi_password("7365667568771").as_deref(), Some("rdetgv"));
        // "aé€" shifted by 3, with the flag for four digits.
        assert_eq!(heidi_password("006400EC20AF30").as_deref(), Some("aé€"));
        assert_eq!(heidi_password(""), None);
        assert_eq!(heidi_password("xyz1"), None);
        assert_eq!(heidi_password("é1"), None);
    }

    #[test]
    fn reads_heidisql_exports() {
        let file = "Language<|||>1<|||>en\r\n\
            Servers\\Prod\\Folder<|||>3<|||>1\r\n\
            Servers\\Prod\\Shop\\Host<|||>1<|||>db.example.com\r\n\
            Servers\\Prod\\Shop\\Port<|||>1<|||>3307\r\n\
            Servers\\Prod\\Shop\\User<|||>1<|||>reader\r\n\
            Servers\\Prod\\Shop\\Password<|||>1<|||>7365667568771\r\n\
            Servers\\Prod\\Shop\\Databases<|||>1<|||>shop;stock\r\n\
            Servers\\Prod\\Shop\\NetType<|||>3<|||>2\r\n\
            Servers\\Prod\\Shop\\SSHtunnelPrivateKey<|||>1<|||>C:\\keys\\id.PPK\r\n\
            Servers\\Prod\\Shop\\shop\\Filter<|||>1<|||>x\r\n\
            Servers\\Postgres\\Host<|||>1<|||>pg\r\n\
            Servers\\Postgres\\NetType<|||>3<|||>8\r\n";
        let contents = parse(file.as_bytes()).unwrap();
        let names: Vec<_> = contents.connections.iter().map(|c| c.connection.name.as_str()).collect();
        assert_eq!(names, ["Shop, shop", "Shop, stock"]);
        let first = &contents.connections[0];
        assert_eq!(first.connection.address(), "reader@db.example.com:3307/shop via db.example.com");
        assert_eq!(first.password.as_deref(), Some("rdetgv"));
        assert!(first.notes[0].contains(".ppk"), "{:?}", first.notes);
        assert!(!first.connection.writable);
    }

    #[test]
    fn reads_heidisql_settings() {
        let file = r#"{"Servers": {
            "A": {"Folder": true, "Shop": {"Host": "a", "User": "u", "Port": "3306", "Databases": "x", "NetType": 2,
                  "SSHtunnelActive": false, "SSL_Active": true, "SSL_Verification": 0, "x": {"t": {}}}},
            "B": {"Folder": 1, "Shop": {"Host": "b", "User": "u", "Port": "3306", "Databases": "", "NetType": 0}}}}"#;
        let mut contents = parse(file.as_bytes()).unwrap();
        contents.name_by_folder();
        let [a, b] = &contents.connections[..] else { panic!("{contents:?}") };
        assert_eq!((a.connection.name.as_str(), b.connection.name.as_str()), ("Shop (A)", "Shop (B)"));
        assert_eq!((&a.connection.ssh, a.connection.tls), (&None, Tls::Unverified));
        assert_eq!((b.connection.address().as_str(), b.notes.len()), ("u@b:3306", 0));
    }

    #[test]
    fn reads_sequel_ace_favorites() {
        let favorite = r#"<dict><key>name</key><string>Shop</string><key>type</key><integer>2</integer>
            <key>host</key><string>127.0.0.1</string><key>port</key><string></string><key>user</key><string>u</string>
            <key>database</key><string>shop</string><key>useSSL</key><integer>0</integer>
            <key>sshHost</key><string>bastion</string><key>sshPort</key><string>2222</string><key>sshUser</key><string>me</string>
            <key>sshKeyLocationEnabled</key><integer>1</integer><key>sshKeyLocation</key><string>~/.ssh/shop</string></dict>
            <dict><key>name</key><string>Local</string><key>type</key><integer>1</integer></dict>"#;
        let saved = format!(
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>Favorites Root</key><dict><key>Children</key><array>
            <dict><key>Name</key><string>Work</string><key>Children</key><array>{favorite}</array></dict></array></dict></dict></plist>"#
        );
        let exported = format!(
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>SPConnectionFavorites</key><array>{favorite}</array></dict></plist>"#
        );
        for file in [saved, exported] {
            let contents = parse(file.as_bytes()).unwrap();
            assert_eq!(contents.skipped, ["Local: it uses a socket"]);
            let connection = &only(&contents).connection;
            assert_eq!(connection.address(), "u@127.0.0.1:3306/shop via bastion");
            let ssh = connection.ssh.as_ref().unwrap();
            assert_eq!((ssh.port, ssh.identity_file.as_deref()), (Some(2222), Some("~/.ssh/shop")));
        }
    }

    #[test]
    fn reads_tableplus_connections() {
        let file = r#"<?xml version="1.0"?><plist version="1.0"><array>
            <dict><key>ConnectionName</key><string>Shop</string><key>Driver</key><string>MySQL</string>
            <key>DatabaseHost</key><string>10.0.0.1</string><key>DatabasePort</key><string></string>
            <key>DatabaseUser</key><string>u</string><key>DatabaseName</key><string>shop</string><key>isOverSSH</key><false/></dict>
            <dict><key>ConnectionName</key><string>Other</string><key>Driver</key><string>PostgreSQL</string>
            <key>DatabaseHost</key><string>pg</string></dict></array></plist>"#;
        let contents = parse(file.as_bytes()).unwrap();
        assert_eq!(only(&contents).connection.address(), "u@10.0.0.1:3306/shop");
        assert_eq!(only(&contents).notes.len(), 2);
    }

    #[test]
    fn reads_dbeaver_connections() {
        let file = r#"{"folders": {}, "connections": {
            "mysql8-1": {"provider": "mysql", "driver": "mysql8", "name": "Shop", "configuration": {"host": "db", "port": "3306",
              "database": "shop", "handlers": {"ssh_tunnel": {"type": "TUNNEL", "enabled": true,
              "properties": {"host": "bastion", "port": 22, "authType": "PUBLIC_KEY", "keyPath": "/k"}}}}},
            "pg": {"provider": "postgresql", "driver": "postgres-jdbc", "name": "P", "configuration": {"host": "x"}}}}"#;
        let contents = parse(file.as_bytes()).unwrap();
        let candidate = only(&contents);
        assert_eq!(candidate.connection.address(), "@db:3306/shop via bastion");
        assert_eq!(candidate.connection.ssh.as_ref().unwrap().identity_file.as_deref(), Some("/k"));
        assert!(candidate.notes.iter().any(|note| note.contains("SSH user")));
    }

    #[test]
    fn reads_workbench_connections() {
        let file = r#"<?xml version="1.0"?><data grt_format="2.0"><value type="list" content-struct-name="db.mgmt.Connection">
            <value type="object" struct-name="db.mgmt.Connection" id="1">
            <link type="object" struct-name="db.mgmt.Driver" key="driver">com.mysql.rdbms.mysql.driver.native_sshtun</link>
            <value type="dict" key="parameterValues"><value type="string" key="hostName">127.0.0.1</value>
            <value type="int" key="port">3306</value><value type="string" key="schema">shop</value>
            <value type="string" key="sshHost">bastion:2222</value><value type="string" key="sshUserName">me</value>
            <value type="string" key="userName">u</value><value type="int" key="useSSL">1</value></value>
            <value type="string" key="name">Shop</value></value></value></data>"#;
        let contents = parse(file.as_bytes()).unwrap();
        let connection = &only(&contents).connection;
        assert_eq!(connection.address(), "u@127.0.0.1:3306/shop via bastion");
        assert_eq!(connection.ssh.as_ref().unwrap().port, Some(2222));
    }

    #[test]
    fn refuses_other_files() {
        for file in [&b"hello"[..], b"{}", b"", b"\xff\xfe", br#"{"copydb_export": 2}"#, b"<plist><dict/></plist>"] {
            assert!(parse(file).is_err());
        }
    }

    #[test]
    fn imports_what_it_exported_once() {
        let connection = |name: &str, writable| Connection {
            writable,
            ..Fields { name: name.into(), user: "u".into(), database: name.into(), ..Default::default() }
                .candidate()
                .connection
        };
        let (source, target) = (connection("Prod", false), connection("Dev", true));
        let job = |name: &str, destination| Job {
            id: Uuid::new_v4(),
            name: name.into(),
            source: source.id,
            source_database: None,
            destination,
            destination_database: None,
            tables: BTreeMap::from([("logs".into(), TableMode::StructureOnly)]),
            include_new_tables: true,
            schedule: Schedule::Every { minutes: 60 },
            scheduled_since: Local::now(),
        };
        let folder = BackupFolder { path: "/backups".into(), keep: Some(2) };
        let jobs = vec![job("Copy", Destination::Connection(target.id)), job("Save", Destination::Folder(folder))];
        let config = Config { connections: vec![source.clone(), target], jobs, ..Default::default() };

        let path = std::env::temp_dir().join(format!("copydb-test-{}.json", Uuid::new_v4()));
        export(&config, &path).unwrap();
        let contents = read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let connections: Vec<_> = contents.connections.into_iter().map(|c| c.connection).collect();
        assert_eq!(connections, config.connections);

        let mut restored = Config::default();
        assert!(add(&mut restored.clone(), Vec::new(), contents.jobs.clone()).is_err());
        for _ in 0..2 {
            add(&mut restored, connections.clone(), contents.jobs.clone()).unwrap();
        }
        assert_eq!(restored.connections, config.connections);
        assert_eq!(restored.jobs.len(), 2);
        assert_eq!(restored.jobs[0].tables, config.jobs[0].tables);

        let again = Connection { id: Uuid::new_v4(), ..source };
        add(&mut restored, vec![again], Vec::new()).unwrap();
        assert_eq!(restored.connections[2].name, "Prod 2");
    }
}
