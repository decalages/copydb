//! Saving tables to a zipped SQL file.
//!
//! The file is written under a temporary name and gets its final name only
//! when it is complete. On macOS it is also written outside the folder when
//! possible: OneDrive, iCloud Drive and the like upload files while they are
//! being written, which makes the writes time out.

use std::{
    fs,
    io::{self, BufWriter, Write as _},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use chrono::{DateTime, Datelike as _, Local, NaiveDateTime, Timelike as _};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::{
    config::{BackupFolder, Outcome, TableMode},
    copy::{
        Batch, Event, OnEvent, Request, SourceTrigger, Summary, begin_reading, read_rows, row_queries,
        source_ddl, source_triggers,
    },
    db::Database,
    sql::{quote_identifier, quote_string},
};

/// Small enough to restore into servers with a low `max_allowed_packet`.
const BATCH_BYTES: usize = 512 * 1024;
const TIME_FORMAT: &str = "%Y-%m-%d %H-%M-%S";
/// Waits between attempts to move the file into a folder that is slow to answer.
const MOVE_RETRIES: [Duration; 3] = [Duration::from_secs(2), Duration::from_secs(10), Duration::from_secs(30)];

const HEADER: &str = "\
-- Saved by Copydb. Restoring replaces the tables in this file.
SET NAMES utf8mb4;
SET time_zone = '+00:00';
SET sql_mode = 'NO_AUTO_VALUE_ON_ZERO,ALLOW_INVALID_DATES';
SET foreign_key_checks = 0, unique_checks = 0;
";
const FOOTER: &str = "\nSET foreign_key_checks = 1, unique_checks = 1;\n";

pub async fn run(
    request: &Request,
    folder: &BackupFolder,
    cancel: &CancellationToken,
    on_event: OnEvent<'_>,
) -> Summary {
    let mut file = None;
    let saved = tokio::select! {
        _ = cancel.cancelled() => None,
        saved = save(request, folder, &mut file, on_event) => Some(saved),
    };
    let result = match (saved, file) {
        (Some(Ok((tables, rows))), Some(file)) => {
            on_event(Event::Phase("Finishing the file"));
            file.finish().await.map(|path| (tables, rows, path))
        }
        (Some(Err(error)), file) => {
            // When the disk is the problem, only the writer knows why.
            let cause = match file {
                Some(file) => file.abandon().await.err(),
                None => None,
            };
            Err(cause.unwrap_or(error))
        }
        (_, file) => {
            if let Some(file) = file {
                file.abandon().await.ok();
            }
            return Summary::unfinished(Outcome::Cancelled);
        }
    };
    match result {
        Ok((tables, rows, path)) => {
            if let Some(keep) = folder.keep
                && let Err(error) = remove_old_backups(&folder.path, &file_stem(&request.job.name), keep)
            {
                on_event(Event::Warning(format!("Older backups were not removed: {error:#}")));
            }
            Summary { outcome: Outcome::Succeeded, tables, rows, file: Some(path) }
        }
        Err(error) => Summary::failed(&error),
    }
}

async fn save(
    request: &Request,
    folder: &BackupFolder,
    slot: &mut Option<BackupFile>,
    on_event: OnEvent<'_>,
) -> Result<(usize, u64)> {
    // Never created here: on a disk that is not connected, that would quietly
    // save the backup somewhere else.
    ensure!(folder.path.is_dir(), "the backup folder {} does not exist", folder.path.display());

    on_event(Event::Phase("Connecting"));
    let endpoint = &request.source;
    let source = Database::open(&endpoint.connection, endpoint.password.as_deref()).await.context("source")?;
    let mut from = source.connect_read_only().await.context("source")?;
    let selected = begin_reading(&mut from, &request.job, on_event).await?;

    let stem = file_stem(&request.job.name);
    let entry = format!("{}.sql", file_stem(&endpoint.connection.database));
    let file = slot.insert(BackupFile::create(&folder.path, &stem, entry, Local::now())?);
    file.write(HEADER).await?;

    on_event(Event::Phase("Saving"));
    on_event(Event::Planned(selected.clone()));
    let mut total = 0;
    let mut triggers = Vec::new();
    for (index, table) in selected.iter().enumerate() {
        on_event(Event::TableStarted(index));
        let save = async {
            let name = quote_identifier(&table.name);
            let ddl = source_ddl(&mut from, &table.name).await?;
            triggers.extend(source_triggers(&mut from, &table.name).await?);
            file.write(format!("\nDROP TABLE IF EXISTS {name};\n{ddl};\n")).await?;
            if request.job.mode_for(&table.name) == TableMode::StructureOnly {
                return Ok(0);
            }
            let (select, insert) = row_queries(&mut from, &table.name, &table.name).await?;
            let (sender, receiver) = mpsc::channel(2);
            let (_, rows) = tokio::try_join!(
                read_rows(&mut from, select, insert, BATCH_BYTES, sender),
                write_rows(file, receiver, on_event),
            )?;
            anyhow::Ok(rows)
        };
        let rows = save.await.with_context(|| format!("table {}", table.name))?;
        on_event(Event::TableLoaded { index, rows });
        total += rows;
    }
    // After all rows, so that restoring does not fire them.
    for trigger in &triggers {
        file.write(trigger_statements(trigger)).await?;
    }
    file.write(FOOTER).await?;
    from.disconnect().await.ok();
    Ok((selected.len(), total))
}

async fn write_rows(
    file: &BackupFile,
    mut receiver: mpsc::Receiver<Batch>,
    on_event: OnEvent<'_>,
) -> Result<u64> {
    let mut written = 0;
    while let Some(mut batch) = receiver.recv().await {
        batch.statement.extend_from_slice(b";\n");
        file.write(batch.statement).await?;
        written += batch.rows;
        on_event(Event::Rows(written));
    }
    Ok(written)
}

fn trigger_statements(trigger: &SourceTrigger) -> String {
    format!(
        "\nSET sql_mode = {};\nDELIMITER ;;\n{};;\nDELIMITER ;\n",
        quote_string(&trigger.sql_mode),
        trigger.statement
    )
}

enum Message {
    Write(Vec<u8>),
    Finish,
}

/// A zip being written. Compression happens on a thread of its own.
struct BackupFile {
    sender: mpsc::Sender<Message>,
    writer: JoinHandle<Result<()>>,
    partial: PathBuf,
    path: PathBuf,
}

impl BackupFile {
    fn create(folder: &Path, stem: &str, entry: String, now: DateTime<Local>) -> Result<Self> {
        let path = folder.join(format!("{stem} {}.zip", now.format(TIME_FORMAT)));
        ensure!(!path.exists(), "{} already exists", path.display());
        let partial = match staging_folder(folder)? {
            Some(staging) => staging.join(format!("copydb-{}.zip.partial", uuid::Uuid::new_v4())),
            None => path.with_extension("zip.partial"),
        };

        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        // It holds a copy of the data, so only its owner may read it.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&partial).with_context(|| format!("cannot create {}", partial.display()))?;

        let (sender, receiver) = mpsc::channel(4);
        let unfinished = partial.clone();
        let writer = tokio::task::spawn_blocking(move || {
            let result = write_zip(file, &entry, now, receiver);
            if !matches!(result, Ok(true)) {
                fs::remove_file(&unfinished).ok();
            }
            result.map(|_| ()).with_context(|| format!("cannot write to {}", unfinished.display()))
        });
        Ok(Self { sender, writer, partial, path })
    }

    async fn write(&self, content: impl Into<Vec<u8>>) -> Result<()> {
        let message = Message::Write(content.into());
        self.sender.send(message).await.map_err(|_| anyhow!("the backup file could not be written"))
    }

    async fn finish(self) -> Result<PathBuf> {
        // If the writer has stopped, waiting for it below tells why.
        self.sender.send(Message::Finish).await.ok();
        self.writer.await??;
        tokio::task::spawn_blocking(move || {
            let moved = retry_timeouts(&MOVE_RETRIES, || fs::rename(&self.partial, &self.path));
            if moved.is_err() {
                fs::remove_file(&self.partial).ok();
            }
            moved.with_context(|| format!("cannot create {}", self.path.display()))?;
            Ok(self.path)
        })
        .await?
    }

    /// Removes the incomplete file. Fails with the reason writing stopped, if
    /// that came first.
    async fn abandon(self) -> Result<()> {
        drop(self.sender);
        self.writer.await?
    }
}

/// Where to write a file meant for `folder`, if not in `folder` itself. Always
/// on the same volume, so that moving the file is a single step.
#[cfg(target_os = "macos")]
fn staging_folder(folder: &Path) -> Result<Option<PathBuf>> {
    use std::os::unix::fs::MetadataExt as _;

    let staging = std::env::temp_dir();
    let same_volume = match (fs::metadata(&staging), fs::metadata(folder)) {
        (Ok(staging), Ok(folder)) => staging.dev() == folder.dev(),
        _ => false,
    };
    if !same_volume {
        return Ok(None);
    }
    // Otherwise this would only come out once everything has been read.
    rustix::fs::access(folder, rustix::fs::Access::WRITE_OK)
        .with_context(|| format!("cannot write to {}", folder.display()))?;
    Ok(Some(staging))
}

#[cfg(not(target_os = "macos"))]
fn staging_folder(_: &Path) -> Result<Option<PathBuf>> {
    Ok(None)
}

fn retry_timeouts(waits: &[Duration], mut attempt: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for wait in waits {
        match attempt() {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => thread::sleep(*wait),
            result => return result,
        }
    }
    attempt()
}

/// Returns whether the content was complete.
fn write_zip(
    file: fs::File,
    entry: &str,
    now: DateTime<Local>,
    mut receiver: mpsc::Receiver<Message>,
) -> Result<bool> {
    let modified = zip::DateTime::from_date_and_time(
        now.year() as u16,
        now.month() as u8,
        now.day() as u8,
        now.hour() as u8,
        now.minute() as u8,
        now.second() as u8,
    )
    .unwrap_or_default();
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(modified)
        .unix_permissions(0o600)
        // Allows more than 4 GB.
        .large_file(true);
    let mut zip = ZipWriter::new(BufWriter::new(file));
    zip.start_file(entry, options)?;
    while let Some(message) = receiver.blocking_recv() {
        match message {
            Message::Write(content) => zip.write_all(&content)?,
            Message::Finish => {
                let file = zip.finish()?.into_inner().map_err(|error| error.into_error())?;
                file.sync_all()?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// `name` without characters that file systems reject.
pub fn file_stem(name: &str) -> String {
    let stem: String = name
        .chars()
        .map(|c| if c.is_control() || r#"/\:*?"<>|"#.contains(c) { '-' } else { c })
        .take(80)
        .collect();
    match stem.trim_matches(|c: char| c == '.' || c.is_whitespace()) {
        "" => "backup".into(),
        stem => stem.into(),
    }
}

/// Only touches files named exactly as this job names them.
fn remove_old_backups(folder: &Path, stem: &str, keep: usize) -> Result<()> {
    let mut backups: Vec<(NaiveDateTime, PathBuf)> = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let time = name
            .to_str()
            .and_then(|name| name.strip_prefix(stem)?.strip_prefix(' ')?.strip_suffix(".zip"))
            .and_then(|time| {
                let parsed = NaiveDateTime::parse_from_str(time, TIME_FORMAT).ok()?;
                (parsed.format(TIME_FORMAT).to_string() == time).then_some(parsed)
            });
        if let Some(time) = time
            && entry.file_type()?.is_file()
        {
            backups.push((time, entry.path()));
        }
    }
    backups.sort_by(|a, b| b.cmp(a));
    for (_, path) in backups.into_iter().skip(keep.max(1)) {
        fs::remove_file(&path).with_context(|| path.display().to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_files_safely() {
        assert_eq!(file_stem("Shop: prod/dev"), "Shop- prod-dev");
        assert_eq!(file_stem("../"), "-");
        assert_eq!(file_stem(" . "), "backup");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn only_complete_files_reach_the_folder() {
        use std::os::unix::fs::PermissionsExt as _;

        let folder = std::env::temp_dir().join(format!("copydb-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&folder).unwrap();
        let names = || -> Vec<_> { fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name()).collect() };
        let create = || BackupFile::create(&folder, "Shop", "shop.sql".into(), Local::now());

        let file = create().unwrap();
        let partial = file.partial.clone();
        file.write("SELECT 1;").await.unwrap();
        assert!(partial.exists() && names().is_empty());
        let path = file.finish().await.unwrap();
        assert!(!partial.exists());
        assert_eq!(names(), [path.file_name().unwrap()]);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_file(path).unwrap();

        let file = create().unwrap();
        let partial = file.partial.clone();
        file.abandon().await.unwrap();
        assert!(!partial.exists() && names().is_empty());

        // The folder goes away before the file is complete.
        let file = create().unwrap();
        let partial = file.partial.clone();
        fs::remove_dir(&folder).unwrap();
        assert!(file.finish().await.is_err());
        assert!(!partial.exists());

        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(create().is_err());
        fs::remove_dir(&folder).unwrap();
    }

    #[test]
    fn retries_only_timeouts() {
        let run = |failures: usize, kind: io::ErrorKind| {
            let mut attempts = 0;
            let result = retry_timeouts(&[Duration::ZERO; 3], || {
                attempts += 1;
                if attempts <= failures { Err(kind.into()) } else { Ok(()) }
            });
            (result.is_ok(), attempts)
        };
        assert_eq!(run(2, io::ErrorKind::TimedOut), (true, 3));
        assert_eq!(run(9, io::ErrorKind::TimedOut), (false, 4));
        assert_eq!(run(9, io::ErrorKind::PermissionDenied), (false, 1));
    }

    #[test]
    fn removes_only_its_own_oldest_backups() {
        let folder = std::env::temp_dir().join(format!("copydb-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&folder).unwrap();
        let kept = [
            "Shop 2026-12-22 07-00-00.zip",
            "Shop 2026-12-23 07-00-00.zip",
            "Shop EU 2020-01-01 07-00-00.zip",
            "Shop 2020-01-01.zip",
            "Shop 2020-01-01 07-00-00 copy.zip",
            "notes.zip",
        ];
        for name in kept.iter().chain(&["Shop 2026-12-21 07-00-00.zip", "Shop 2025-12-31 07-00-00.zip"]) {
            fs::write(folder.join(name), "").unwrap();
        }
        remove_old_backups(&folder, "Shop", 2).unwrap();
        let mut left: Vec<_> =
            fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        let mut expected = kept.to_vec();
        expected.sort();
        assert_eq!(left, expected);
        fs::remove_dir_all(folder).unwrap();
    }
}
