//! The app alone, for Windows: `copydb.exe` would open a console window too.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> anyhow::Result<()> {
    copydb::ui::run()
}
