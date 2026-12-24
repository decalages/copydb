//! Finding a newer version on GitHub and putting it in place of this one.
//!
//! The new version is unpacked beside the installed one and has to start
//! before anything is replaced. Replacing is then only a matter of renaming.

use std::{
    collections::BTreeMap,
    fs,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::{
    config::{load_password, save_password},
    program,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const LATEST: &str = "https://api.github.com/repos/decalages/copydb/releases/latest";
const PACKAGE: &str = if cfg!(target_os = "macos") {
    "macos-universal.dmg"
} else if cfg!(windows) {
    "windows-x86_64.zip"
} else {
    "linux-x86_64.tar.gz"
};
const MAX_PACKAGE_BYTES: u64 = 500_000_000;
const STAGING: &str = ".copydb-update";

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub page: String,
    package: Option<Package>,
}

#[derive(Clone, Debug, PartialEq)]
struct Package {
    name: String,
    url: String,
    sha256: String,
}

/// The newest release, if it is newer than this program.
pub fn find() -> Result<Option<Release>> {
    find_at(&latest_url())
}

/// Only builds for testing can look elsewhere.
fn latest_url() -> String {
    #[cfg(feature = "driver")]
    if let Ok(url) = std::env::var("COPYDB_UPDATE_URL") {
        return url;
    }
    LATEST.into()
}

fn find_at(url: &str) -> Result<Option<Release>> {
    let text = agent(url)
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .and_then(|mut response| response.body_mut().read_to_string())
        .context("cannot ask GitHub for the latest version")?;
    let release = parse(&text).context("GitHub's answer about the latest version is not understood")?;
    Ok(Some(release).filter(|release| is_newer(&release.version, VERSION)))
}

// The suggested replacement needs a C compiler, and MySQL already uses this one.
#[allow(deprecated)]
fn agent(url: &str) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build();
    ureq::Agent::config_builder()
        // Also refuses to be redirected to an address without encryption.
        .https_only(url.starts_with("https:"))
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_global(Some(Duration::from_secs(900)))
        .user_agent(concat!("copydb/", env!("CARGO_PKG_VERSION")))
        .tls_config(tls)
        .build()
        .new_agent()
}

fn parse(text: &str) -> Result<Release> {
    #[derive(Deserialize)]
    struct Answer {
        tag_name: String,
        html_url: String,
        assets: Vec<Asset>,
    }
    #[derive(Deserialize)]
    struct Asset {
        name: String,
        browser_download_url: String,
        digest: Option<String>,
    }
    let answer: Answer = serde_json::from_str(text)?;
    let version = answer.tag_name.trim_start_matches('v').to_string();
    numbers(&version).context("the version is not a number")?;
    let package = answer.assets.into_iter().find(|asset| asset.name.ends_with(PACKAGE)).and_then(|asset| {
        let sha256 = asset.digest?.strip_prefix("sha256:")?.to_lowercase();
        Some(Package { name: asset.name, url: asset.browser_download_url, sha256 })
    });
    Ok(Release { version, page: answer.html_url, package })
}

fn numbers(version: &str) -> Option<[u64; 3]> {
    let parts: Vec<u64> = version.split('.').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

fn is_newer(candidate: &str, current: &str) -> bool {
    numbers(candidate) > numbers(current)
}

/// A new version that is ready to replace the installed one.
#[derive(Debug)]
pub struct Prepared {
    pub version: String,
    location: PathBuf,
    staging: PathBuf,
}

/// Downloads and unpacks the release, and checks that it starts here.
pub fn prepare(release: &Release) -> Result<Prepared> {
    ensure!(!cfg!(debug_assertions) || cfg!(feature = "driver"), "a development build does not update itself");
    prepare_at(release, &program::location()?)
}

fn prepare_at(release: &Release, location: &Path) -> Result<Prepared> {
    let package = release.package.as_ref().context("this version has no download for this system")?;
    let folder = location.parent().context("cannot tell where Copydb is installed")?;
    let staging = folder.join(STAGING);
    remove_staging(&staging);
    fs::create_dir(&staging)
        .with_context(|| format!("Copydb cannot be replaced, as {} is not writable", folder.display()))?;
    // From here on, dropping it removes the folder.
    let prepared = Prepared { version: release.version.clone(), location: location.into(), staging };

    let file = prepared.staging.join("package");
    download(package, &file)?;
    unpack(&file, &prepared.new_files(), &package.name)?;
    fs::remove_file(&file).ok();

    let output = program::command(prepared.program()).arg("--version").stdin(Stdio::null()).output();
    let output = output.context("the new version does not start on this computer")?;
    let answer = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success() && answer.trim() == format!("copydb {}", release.version),
        "the new version does not start on this computer"
    );
    Ok(prepared)
}

fn download(package: &Package, path: &Path) -> Result<()> {
    let fetch = || -> Result<String> {
        let mut response = agent(&package.url).get(&package.url).call()?;
        let mut reader = response.body_mut().with_config().limit(MAX_PACKAGE_BYTES).reader();
        let mut file = fs::File::create_new(path)?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 128 * 1024];
        loop {
            let length = reader.read(&mut buffer)?;
            if length == 0 {
                break;
            }
            hash.update(&buffer[..length]);
            file.write_all(&buffer[..length])?;
        }
        file.sync_all()?;
        Ok(hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
    };
    let sha256 = fetch().context("cannot download the new version")?;
    ensure!(sha256 == package.sha256, "the download is damaged: its checksum is wrong");
    Ok(())
}

fn run(command: &mut Command) -> Result<()> {
    let output = command.stdin(Stdio::null()).output()?;
    ensure!(
        output.status.success(),
        "{} failed: {}",
        command.get_program().display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Puts the content of the package in `files`, without its top folder.
fn unpack(package: &Path, files: &Path, name: &str) -> Result<()> {
    let unpack = || -> Result<()> {
        fs::create_dir(files)?;
        if name.ends_with(".dmg") {
            let mount = files.with_file_name("mount");
            fs::create_dir(&mount)?;
            run(program::command("/usr/bin/hdiutil")
                .args(["attach", "-quiet", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint"])
                .arg(&mount)
                .arg(package))?;
            let app = files.join("Copydb.app");
            let copied = run(program::command("/usr/bin/ditto").arg(mount.join("Copydb.app")).arg(&app));
            let detached = run(program::command("/usr/bin/hdiutil").args(["detach", "-quiet", "-force"]).arg(&mount));
            copied.and(detached)?;
            run(program::command("/usr/bin/codesign").args(["--verify", "--strict"]).arg(&app))
        } else if name.ends_with(".zip") {
            let mut archive = zip::ZipArchive::new(fs::File::open(package)?)?;
            for index in 0..archive.len() {
                let mut entry = archive.by_index(index)?;
                let path = entry.enclosed_name().context("it holds an unsafe path")?;
                // The programs are all in the top folder.
                if entry.is_file()
                    && path.components().count() == 2
                    && let Some(name) = path.file_name()
                {
                    std::io::copy(&mut entry, &mut fs::File::create_new(files.join(name))?)?;
                }
            }
            Ok(())
        } else {
            run(program::command("tar").arg("-xzf").arg(package).args(["--strip-components=1", "-C"]).arg(files))
        }
    };
    unpack().context("cannot unpack the new version")
}

impl Prepared {
    fn new_files(&self) -> PathBuf {
        self.staging.join("new")
    }

    /// The program to run in a terminal, in the new files.
    fn program(&self) -> PathBuf {
        self.new_files().join(if cfg!(target_os = "macos") {
            "Copydb.app/Contents/MacOS/copydb"
        } else if cfg!(windows) {
            "copydb.exe"
        } else {
            "copydb"
        })
    }

    /// The new files, with the installed ones they replace.
    fn replacements(&self) -> Vec<(PathBuf, PathBuf)> {
        let new = self.new_files();
        if cfg!(target_os = "macos") {
            vec![(new.join("Copydb.app"), self.location.clone())]
        } else if cfg!(windows) {
            ["copydb-gui.exe", "copydb.exe"]
                .map(|name| (new.join(name), self.location.with_file_name(name)))
                .into()
        } else {
            vec![(new.join("copydb"), self.location.clone())]
        }
    }

    /// Replaces the installed version, or changes nothing. This process keeps
    /// running from the old files, which are removed later.
    pub fn install(self) -> Result<Installed> {
        let old = self.staging.join("old");
        fs::create_dir(&old)?;
        let mut undo: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut replace = || -> std::io::Result<()> {
            for (new, installed) in self.replacements() {
                let kept = old.join(installed.file_name().unwrap_or_default());
                if installed.exists() {
                    fs::rename(&installed, &kept)?;
                    undo.push((kept, installed.clone()));
                }
                fs::rename(&new, &installed)?;
            }
            Ok(())
        };
        if let Err(error) = replace() {
            for (kept, installed) in undo.iter().rev() {
                // A renamed app is a folder, which must be out of the way.
                if installed.exists() {
                    let failed = self.staging.join(format!("failed-{}", Uuid::new_v4()));
                    fs::rename(installed, failed).ok();
                }
                if let Err(error) = fs::rename(kept, installed) {
                    bail!("the update failed, and {} could not be put back: {error}", installed.display());
                }
            }
            return Err(error).context("cannot replace the installed version");
        }
        Ok(Installed { location: self.location.clone(), _prepared: self })
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        remove_staging(&self.staging);
    }
}

fn remove_staging(staging: &Path) {
    // Left mounted if the app was killed while unpacking.
    let mount = staging.join("mount");
    if cfg!(target_os = "macos") && mount.is_dir() {
        run(program::command("/usr/bin/hdiutil").args(["detach", "-quiet", "-force"]).arg(&mount)).ok();
    }
    fs::remove_dir_all(staging).ok();
}

/// Removes what an earlier update left behind. Windows cannot remove a
/// program that is still running.
pub fn clean_up() {
    if let Ok(location) = program::location()
        && let Some(folder) = location.parent()
    {
        remove_staging(&folder.join(STAGING));
    }
}

/// The new version, in place.
pub struct Installed {
    location: PathBuf,
    /// Holds the files this process still runs from.
    _prepared: Prepared,
}

impl Installed {
    pub fn open(&self, arguments: &[&str]) -> Result<()> {
        program::open_another(&self.location, arguments)
    }

    /// Hands the passwords to the new version. The macOS keychain only trusts
    /// the exact program that saved them, and would ask about each one again,
    /// which holds up scheduled jobs until somebody answers.
    pub fn hand_over(&self, passwords: &BTreeMap<Uuid, String>) -> Result<()> {
        if !cfg!(target_os = "macos") || passwords.is_empty() {
            return Ok(());
        }
        let result = self.send(passwords);
        if result.is_err() {
            // It may have removed some already.
            for (id, password) in passwords {
                replace_password(*id, password)?;
            }
        }
        result.context("cannot hand the passwords to the new version")
    }

    fn send(&self, passwords: &BTreeMap<Uuid, String>) -> Result<()> {
        let mut child = program::command(self.location.join("Contents/MacOS/copydb"))
            .arg(ADOPT)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // Closes the pipe, which ends the list.
        child.stdin.take().context("no pipe")?.write_all(&serde_json::to_vec(passwords)?)?;
        ensure!(child.wait()?.success(), "it reported a problem");
        Ok(())
    }
}

/// The hidden command behind `hand_over`.
pub const ADOPT: &str = "adopt-passwords";

pub fn adopt_passwords(input: impl std::io::Read) -> Result<()> {
    let passwords: BTreeMap<Uuid, String> = serde_json::from_reader(input)?;
    for (id, password) in passwords {
        replace_password(id, &password)?;
    }
    Ok(())
}

/// Saved as a new item, which trusts the program that saves it.
fn replace_password(id: Uuid, password: &str) -> Result<()> {
    save_password(id, "")?;
    save_password(id, password)
}

/// The saved passwords. Those that cannot be read are left as they are.
pub fn passwords(connections: impl IntoIterator<Item = Uuid>) -> BTreeMap<Uuid, String> {
    if !cfg!(target_os = "macos") {
        return BTreeMap::new();
    }
    connections.into_iter().filter_map(|id| Some((id, load_password(id).ok()??))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(!is_newer("0.4.0", "0.4.0") && !is_newer("0.3.9", "0.4.0"));
        assert!(!is_newer("nightly", "0.4.0"));
    }

    #[test]
    fn reads_a_release() {
        let answer = |version: &str| {
            format!(
                r#"{{"tag_name": "{version}", "html_url": "https://p", "assets": [
                {{"name": "SHA256SUMS.txt", "browser_download_url": "https://s", "digest": "sha256:00"}},
                {{"name": "copydb-9.0.0-{PACKAGE}", "browser_download_url": "https://d", "digest": "sha256:AB"}}]}}"#
            )
        };
        let release = parse(&answer("v9.0.0")).unwrap();
        assert_eq!((release.version.as_str(), release.page.as_str()), ("9.0.0", "https://p"));
        let package = release.package.unwrap();
        assert_eq!((package.url.as_str(), package.sha256.as_str()), ("https://d", "ab"));
        assert!(parse(&answer("../9")).is_err());
    }

    fn installation() -> (PathBuf, Prepared) {
        let folder = std::env::temp_dir().join(format!("copydb-test-{}", Uuid::new_v4()));
        let staging = folder.join(STAGING);
        fs::create_dir_all(staging.join("new")).unwrap();
        let name = if cfg!(target_os = "macos") { "Copydb.app" } else if cfg!(windows) { "copydb-gui.exe" } else { "copydb" };
        let prepared = Prepared { version: "9.0.0".into(), location: folder.join(name), staging };
        for (new, installed) in prepared.replacements() {
            for (path, content) in [(new, "new"), (installed, "old")] {
                if cfg!(target_os = "macos") {
                    fs::create_dir(&path).unwrap();
                    fs::write(path.join("file"), content).unwrap();
                } else {
                    fs::write(path, content).unwrap();
                }
            }
        }
        (folder, prepared)
    }

    fn content(path: &Path) -> String {
        fs::read_to_string(if path.is_dir() { path.join("file") } else { path.into() }).unwrap()
    }

    #[test]
    fn replaces_everything_or_nothing() {
        let (folder, prepared) = installation();
        let installed: Vec<_> = prepared.replacements().into_iter().map(|(_, installed)| installed).collect();
        let done = prepared.install().unwrap();
        assert!(installed.iter().all(|path| content(path) == "new"));
        drop(done);
        assert!(!folder.join(STAGING).exists());
        fs::remove_dir_all(folder).unwrap();

        let (folder, prepared) = installation();
        let replacements = prepared.replacements();
        let (last, _) = replacements.last().unwrap();
        if last.is_dir() { fs::remove_dir_all(last).unwrap() } else { fs::remove_file(last).unwrap() }
        assert!(prepared.install().is_err());
        assert!(replacements.iter().all(|(_, installed)| content(installed) == "old"));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn unpacks_the_programs() {
        let folder = std::env::temp_dir().join(format!("copydb-test-{}", Uuid::new_v4()));
        fs::create_dir(&folder).unwrap();
        let package = folder.join("package");
        let mut zip = zip::ZipWriter::new(fs::File::create(&package).unwrap());
        for name in ["copydb-9/copydb.exe", "copydb-9/copydb-gui.exe", "copydb-9/more/other"] {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(name.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        let files = folder.join("new");
        unpack(&package, &files, "copydb-9-windows-x86_64.zip").unwrap();
        assert_eq!(fs::read(files.join("copydb.exe")).unwrap(), b"copydb-9/copydb.exe");
        assert_eq!(fs::read_dir(&files).unwrap().count(), 2);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn refuses_a_damaged_download() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/p", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = [0; 2048];
                assert!(stream.read(&mut request).unwrap() > 0);
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc").unwrap();
            }
        });
        let path = std::env::temp_dir().join(format!("copydb-test-{}", Uuid::new_v4()));
        let good = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        for (sha256, works) in [("00", false), (good, true)] {
            let package = Package { name: "p".into(), url: url.clone(), sha256: sha256.into() };
            assert_eq!(download(&package, &path).is_ok(), works);
            fs::remove_file(&path).unwrap();
        }
    }
}
