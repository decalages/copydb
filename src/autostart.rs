//! Opening the app when the user logs in.
//!
//! macOS uses a launch agent, Linux an autostart entry and Windows the `Run`
//! key of the registry. All of them belong to the user and need no rights.

#[cfg(not(windows))]
use std::path::Path;

use anyhow::Result;

use crate::program;

const NAME: &str = if cfg!(target_os = "macos") { "io.github.decalages.copydb" } else { "Copydb" };

pub fn is_enabled() -> bool {
    system::is_enabled(NAME)
}

pub fn enable() -> Result<()> {
    system::enable(NAME, &program::location()?)
}

pub fn disable() -> Result<()> {
    system::disable(NAME)
}

/// Follows the app when it was moved, or unpacked again as a newer version.
pub fn refresh() -> Result<()> {
    if is_enabled() { enable() } else { Ok(()) }
}

#[cfg(not(windows))]
fn write(path: &Path, content: &[u8]) -> Result<()> {
    use anyhow::Context as _;

    if std::fs::read(path).is_ok_and(|existing| existing == content) {
        return Ok(());
    }
    let write = || {
        std::fs::create_dir_all(path.parent().unwrap_or(path))?;
        std::fs::write(path, content)
    };
    write().with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(not(windows))]
fn remove(path: &Path) -> Result<()> {
    use anyhow::Context as _;

    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::path::{Path, PathBuf};

    use anyhow::{Context as _, Result};
    use plist::{Dictionary, Value};

    use crate::program::BACKGROUND;

    fn file(name: &str) -> Result<PathBuf> {
        let home = dirs::home_dir().context("no home folder")?;
        Ok(home.join("Library/LaunchAgents").join(format!("{name}.plist")))
    }

    pub fn is_enabled(name: &str) -> bool {
        file(name).is_ok_and(|file| file.is_file())
    }

    pub fn enable(name: &str, location: &Path) -> Result<()> {
        let location = location.to_str().context("the folder of Copydb has an unusual name")?;
        // Through `open`, so that macOS knows it as the app, and does not start
        // it twice when it is already reopening windows from last time.
        let arguments: &[&str] = if location.ends_with(".app") {
            &["/usr/bin/open", "-g", location, "--args", BACKGROUND]
        } else {
            &[location, BACKGROUND]
        };
        let mut agent = Dictionary::new();
        agent.insert("Label".into(), name.into());
        // The name to show in System Settings, instead of “open”.
        agent.insert("AssociatedBundleIdentifiers".into(), "io.github.decalages.copydb".into());
        agent.insert("ProgramArguments".into(), arguments.iter().map(|a| Value::from(*a)).collect::<Vec<_>>().into());
        agent.insert("RunAtLoad".into(), true.into());
        agent.insert("ProcessType".into(), "Interactive".into());
        let mut content = Vec::new();
        Value::Dictionary(agent).to_writer_xml(&mut content)?;
        super::write(&file(name)?, &content)
    }

    pub fn disable(name: &str) -> Result<()> {
        super::remove(&file(name)?)
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::path::{Path, PathBuf};

    use anyhow::{Context as _, Result, ensure};

    use crate::program::BACKGROUND;

    fn file(name: &str) -> Result<PathBuf> {
        let folder = dirs::config_dir().context("no configuration folder on this system")?;
        Ok(folder.join("autostart").join(format!("{}.desktop", name.to_lowercase())))
    }

    pub fn is_enabled(name: &str) -> bool {
        file(name).is_ok_and(|file| file.is_file())
    }

    pub fn enable(name: &str, location: &Path) -> Result<()> {
        let location = location.to_str().context("the folder of Copydb has an unusual name")?;
        super::write(&file(name)?, entry(name, location)?.as_bytes())
    }

    pub(super) fn entry(name: &str, location: &str) -> Result<String> {
        ensure!(!location.contains(char::is_control), "the folder of Copydb has an unusual name");
        let mut quoted = String::new();
        for c in location.chars() {
            match c {
                // Escaped once for the quotes, and once more for the file format.
                '"' | '`' | '$' => quoted.extend(['\\', '\\', c]),
                '\\' => quoted.push_str(r"\\\\"),
                '%' => quoted.push_str("%%"),
                c => quoted.push(c),
            }
        }
        Ok(format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec=\"{quoted}\" {BACKGROUND}\n\
             Icon=copydb\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
        ))
    }

    pub fn disable(name: &str) -> Result<()> {
        super::remove(&file(name)?)
    }
}

#[cfg(windows)]
mod system {
    use std::path::Path;

    use anyhow::{Context as _, Result};
    use windows_registry::CURRENT_USER;

    use crate::program::BACKGROUND;

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// Where Task Manager records that the user turned an entry off.
    const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

    pub fn is_enabled(name: &str) -> bool {
        let exists = CURRENT_USER.open(RUN).and_then(|key| key.get_string(name)).is_ok();
        let turned_off = CURRENT_USER
            .open(APPROVED)
            .and_then(|key| key.get_value(name))
            .is_ok_and(|value| value.first().is_some_and(|flag| flag & 1 == 1));
        exists && !turned_off
    }

    pub fn enable(name: &str, location: &Path) -> Result<()> {
        let command = format!("\"{}\" {BACKGROUND}", location.display());
        CURRENT_USER
            .create(RUN)
            .and_then(|key| key.set_string(name, &command))
            .context("cannot change the programs that start with Windows")?;
        if let Ok(key) = CURRENT_USER.options().read().write().open(APPROVED) {
            key.remove_value(name).ok();
        }
        Ok(())
    }

    pub fn disable(name: &str) -> Result<()> {
        if !CURRENT_USER.open(RUN).and_then(|key| key.get_string(name)).is_ok() {
            return Ok(());
        }
        CURRENT_USER
            .create(RUN)
            .and_then(|key| key.remove_value(name))
            .context("cannot change the programs that start with Windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Uses an entry of its own, which is removed again.
    #[test]
    fn turns_on_and_off() {
        let name = format!("copydb-test-{}", uuid::Uuid::new_v4());
        let location = std::env::temp_dir().join("Copy & db.app");
        assert!(!system::is_enabled(&name));
        system::enable(&name, &location).unwrap();
        let enabled = system::is_enabled(&name);
        system::disable(&name).unwrap();
        assert!(enabled && !system::is_enabled(&name));
        system::disable(&name).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn quotes_the_program() {
        let entry = system::entry("Copydb", "/opt/100% \"$x\"/copydb").unwrap();
        assert!(entry.contains(r#"Exec="/opt/100%% \\"\\$x\\"/copydb" --background"#), "{entry}");
    }
}
