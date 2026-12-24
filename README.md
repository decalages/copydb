# Copydb

A desktop app that copies MySQL tables from one database to another, for example from production to a development machine. It can also save them to a zipped backup file. Copies run by hand or on a schedule, and either side can be reached through an SSH tunnel.

Built with Rust, [GPUI Kit](https://github.com/longbridge/gpui-kit) and [mysql_async](https://github.com/blackbeam/mysql_async).

**[Download the latest version](https://github.com/decalages/copydb/releases/latest)** for macOS, Windows or Linux, or see the [website](https://decalages.github.io/copydb/).

![A job that copies the tables of a production database to a development one](https://raw.githubusercontent.com/decalages/copydb/main/docs/images/job.png)

## Installation

- macOS (Apple Silicon and Intel): open the `.dmg` and drag Copydb onto Applications. Or with Homebrew, which also adds the `copydb` command: `brew install --cask decalages/tap/copydb`. That cask also removes the quarantine that macOS puts on downloads, so macOS opens Copydb without checking it first.
- Windows: extract the `.zip`, then open `copydb-gui.exe`. `copydb.exe` is the same program for terminals and scripts.
- Linux (x86-64): extract the `.tar.gz`, then run `./copydb`. For an entry in the applications menu, copy `copydb` to a folder of your `PATH`, `copydb.desktop` to `~/.local/share/applications` and `copydb.png` to `~/.local/share/icons`.

The programs are not signed by a registered developer, so the system may block the first launch:

- macOS: System Settings → Privacy & Security → “Open Anyway”, or `xattr -dr com.apple.quarantine /Applications/Copydb.app`.
- Windows: “More info” → “Run anyway”.

It has been used with MySQL on macOS. The Windows and Linux versions, MariaDB and TLS connections are untested.

## First steps

1. Add a connection for the source and one for the destination. Leave **Database** empty to choose among all databases of the server in each job.
2. On the destination, turn on **Allow jobs to replace tables**. Without a database, it applies to all of them.
3. Create a job: choose the tables and, if you like, a schedule.

## What a copy does

- Every selected table is loaded under a temporary name first. The existing tables are replaced only after all of them have arrived, so a copy that fails or is cancelled leaves the destination as it was. This needs room for both versions on the destination.
- All tables are read from one consistent snapshot of the source, in a read-only session.
- Structure, indexes, foreign keys, checks and triggers are copied along with the rows. Triggers are created without their original `DEFINER`.
- Tables that are not part of the job stay untouched, including foreign keys that point to replaced tables.
- **Structure only** leaves the table empty on the destination, which suits logs and sessions.

Views, procedures and events are not copied.

A connection cannot be a destination until that is allowed on the connection itself. A copy also stops if the source and destination turn out to be the same database.

## Backup files

Choose **Zipped backup file** under **Copy to** to save the tables instead of copying them into a database. Every run adds a file such as `Refresh shop 2026-12-23 07-00-00.zip` to the folder, holding one SQL file. Set **Backups to keep** to remove the job's oldest files after a successful run; leave it empty to keep them all.

The folder can be one that OneDrive, iCloud Drive or a similar app syncs. On macOS, a file only appears there once it is complete, as long as the folder is on the startup disk.

To restore one, which replaces the tables it contains:

```bash
unzip -p "Refresh shop 2026-12-23 07-00-00.zip" | mysql my_database
```

The files are not encrypted. On macOS and Linux only your user account can read them.

## Import and export

**Import and export** in the sidebar adds connections saved by other clients. The ones found on this computer have a button of their own; for the others, choose the file:

| Client | File |
|---|---|
| HeidiSQL | On Windows, the file from **Tools → Export settings file**, or `portable_settings.txt`. Elsewhere, `~/.config/heidisql/settings.json` |
| Sequel Ace, Sequel Pro | `Favorites.plist`, or a file of exported favorites |
| TablePlus | `Connections.plist` from its `Data` folder. Its own encrypted exports cannot be read |
| DBeaver | `data-sources.json`, or an exported project (`.dbp`) |
| MySQL Workbench | `connections.xml` |

- Only HeidiSQL's passwords are imported, into the system keychain. The other clients lock theirs away, so enter them once in Copydb.
- Imported connections never allow jobs to replace tables until you turn that on.
- SSH passwords are not imported, and PuTTY keys (`.ppk`) do not work with the system's `ssh`. Convert them with `puttygen key.ppk -O private-openssh -o key`, then choose the new file.
- Connections that use a socket or a named pipe are left out.

**Export** saves all connections and jobs to one file, without passwords. Importing it brings back the jobs with their schedules, and the databases where they may replace tables.

## Schedules

Scheduled jobs run while the app is open, including when its window is closed (see below). A run that was missed, because the computer slept or the app was not open, happens once as soon as possible.

To run a job without the app, for example from cron or launchd:

```bash
copydb run "Job name"
```

On macOS the program is `/Applications/Copydb.app/Contents/MacOS/copydb`.

## Running in the background

**Settings** has a switch to start Copydb when you log in. It then starts without opening its window.

Copydb shows an icon in the macOS menu bar, or in the notification area on Windows and Linux. Its menu opens the window and quits the app. On Windows and Linux, closing the window keeps Copydb running as long as that icon is there; without it, closing the window quits. GNOME only shows such icons with an extension such as AppIndicator.

Opening Copydb again while it runs shows the window of the running one.

## Updates

Once a day, Copydb asks GitHub whether there is a newer version. In **Settings** you can turn that off, or have updates installed automatically. They are then installed when no job is running and the window is closed; with the window open, Copydb offers to restart.

A download is only used if its checksum matches the one GitHub publishes and the new version starts on your computer. The folder that holds Copydb must be writable. On macOS, saved passwords are handed to the new version, so that the keychain does not ask about each of them again. It does ask after an update installed by hand.

## SSH

Tunnels use the system's `ssh`, so aliases, jump hosts and keys from `~/.ssh/config` and the SSH agent work as usual. Password logins are not supported. Connect to a new server once from a terminal to accept its host key.

The MySQL host and port are the ones seen from the SSH server, often `127.0.0.1` and `3306`.

## Where things are kept

Connections, jobs and history are in `~/Library/Application Support/copydb` on macOS, `~/.config/copydb` on Linux and `%APPDATA%\copydb` on Windows. Passwords are in the system keychain. `COPYDB_CONFIG_DIR` changes the folder.

## MySQL permissions

- Source: `SELECT`, plus `TRIGGER` to copy triggers.
- Destination: `SELECT`, `INSERT`, `CREATE`, `ALTER`, `DROP`, `INDEX`, `REFERENCES` and `TRIGGER`.

## Development

`src/copy.rs` holds the copy itself, `src/backup.rs` the backup files and `src/ui` the interface.

```bash
cargo run
cargo test
scripts/bundle-macos.sh   # builds target/Copydb.app
```

Pushing a `v*` tag builds the programs for every system and publishes them as a release.

The integration tests need `mysqld` and use throwaway servers:

```bash
scripts/test-servers.sh start /tmp/copydb-servers
source /tmp/copydb-servers/env && cargo test -- --include-ignored
scripts/test-servers.sh stop /tmp/copydb-servers
```

To script the real interface, build with `--features driver`; see [Driving an app](https://gpui-kit.com/docs/driver).
