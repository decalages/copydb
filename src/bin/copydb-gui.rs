//! The app alone, for Windows: `copydb.exe` would open a console window too.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> anyhow::Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    copydb::ui::run(&arguments.iter().map(String::as_str).collect::<Vec<_>>())
}
