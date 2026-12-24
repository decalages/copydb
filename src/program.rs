//! Where this program is installed.

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

use anyhow::{Context as _, Result, ensure};

/// The variable that replaces the default configuration folder.
pub const CONFIG_FOLDER: &str = "COPYDB_CONFIG_DIR";
/// Opens the app without a window.
pub const BACKGROUND: &str = "--background";
/// Waits for the version that was just replaced to quit.
pub const UPDATED: &str = "--updated";

/// Read once, early: after an update the system may report the old file.
fn executable() -> Result<&'static Path> {
    static EXECUTABLE: OnceLock<Option<PathBuf>> = OnceLock::new();
    EXECUTABLE
        .get_or_init(|| std::env::current_exe().ok())
        .as_deref()
        .context("cannot tell where Copydb is installed")
}

/// What opens the app: `Copydb.app` on macOS, otherwise the program itself.
pub fn location() -> Result<PathBuf> {
    let executable = executable()?;
    if cfg!(target_os = "macos") {
        let bundle = executable.ancestors().find(|path| path.extension().is_some_and(|ext| ext == "app"));
        if let Some(bundle) = bundle {
            // macOS runs a freshly downloaded app from a temporary copy.
            ensure!(
                !bundle.starts_with("/Volumes") && !bundle.components().any(|c| c.as_os_str() == "AppTranslocation"),
                "move Copydb to the Applications folder first, then open it from there"
            );
            return Ok(bundle.into());
        }
    }
    if cfg!(windows) {
        // The other one opens a console window.
        let gui = executable.with_file_name("copydb-gui.exe");
        if gui.is_file() {
            return Ok(gui);
        }
    }
    Ok(executable.into())
}

/// A command that does not flash a console window on Windows.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    command
}

/// Opens the app at `location` next to this process.
pub fn open_another(location: &Path, arguments: &[&str]) -> Result<()> {
    let mut command = if location.extension().is_some_and(|ext| ext == "app") {
        let mut open = command("/usr/bin/open");
        open.arg("-n").arg(location);
        // Not every version of macOS passes the environment on.
        if let Ok(folder) = std::env::var(CONFIG_FOLDER) {
            open.arg("--env").arg(format!("{CONFIG_FOLDER}={folder}"));
        }
        open.arg("--args");
        open
    } else {
        command(location)
    };
    command.args(arguments).spawn().with_context(|| format!("cannot open {}", location.display()))?;
    Ok(())
}
