//! Copying tables.
//!
//! Every table is first loaded under a temporary name. Only when all of them
//! have arrived do they replace the existing tables, so a run that fails or is
//! cancelled leaves the destination as it was.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use mysql_async::{Conn, prelude::*};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    backup,
    config::{BackupFolder, Connection, Job, Outcome, TableMode},
    db::{Database, TableInfo, list_tables},
    sql::{Encoding, push_literal, quote_identifier, quote_string, staging_definition, without_definer},
};

const STAGING_PREFIX: &str = "_copydb_staging_";
const BATCH_BYTES: usize = 2 * 1024 * 1024;

/// A database and the password to open it with.
pub struct Endpoint {
    pub connection: Connection,
    pub password: Option<String>,
}

pub enum Target {
    Database(Endpoint),
    Folder(BackupFolder),
}

pub struct Request {
    pub job: Job,
    pub source: Endpoint,
    pub destination: Target,
}

pub type OnEvent<'a> = &'a (dyn Fn(Event) + Send + Sync);

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Phase(&'static str),
    /// The tables about to be copied, with estimated row counts.
    Planned(Vec<TableInfo>),
    TableStarted(usize),
    /// Rows written so far for the table that started last.
    Rows(u64),
    TableLoaded { index: usize, rows: u64 },
    Warning(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub outcome: Outcome,
    pub tables: usize,
    pub rows: u64,
    pub file: Option<PathBuf>,
}

impl Summary {
    pub(crate) fn unfinished(outcome: Outcome) -> Self {
        Self { outcome, tables: 0, rows: 0, file: None }
    }

    pub(crate) fn failed(error: &anyhow::Error) -> Self {
        Self::unfinished(Outcome::Failed(describe(error)))
    }
}

struct StagedTable {
    name: String,
    staging: String,
    deferred: Vec<String>,
    triggers: Vec<SourceTrigger>,
    rows: u64,
}

pub(crate) struct SourceTrigger {
    pub name: String,
    pub sql_mode: String,
    pub statement: String,
}

pub async fn run(
    request: &Request,
    cancel: &CancellationToken,
    on_event: OnEvent<'_>,
) -> Summary {
    let target = match &request.destination {
        Target::Database(endpoint) => endpoint,
        Target::Folder(folder) => return backup::run(request, folder, cancel, on_event).await,
    };
    let failed = |error: anyhow::Error| Summary::failed(&error);
    let cancelled = Summary::unfinished(Outcome::Cancelled);

    if let Err(error) = check_connections(&request.source.connection, &target.connection) {
        return failed(error);
    }

    on_event(Event::Phase("Connecting"));
    let databases = async {
        let source = Database::open(&request.source.connection, request.source.password.as_deref());
        let destination =
            Database::open(&target.connection, target.password.as_deref());
        tokio::try_join!(
            async { source.await.context("source") },
            async { destination.await.context("destination") },
        )
    };
    let (source, destination) = tokio::select! {
        _ = cancel.cancelled() => return cancelled,
        databases = databases => match databases {
            Ok(databases) => databases,
            Err(error) => return failed(error),
        },
    };

    // Staging tables may only be cleaned up by the run that owns the lock.
    let locked = AtomicBool::new(false);
    let loaded = tokio::select! {
        _ = cancel.cancelled() => None,
        loaded = load(request, &source, &destination, &locked, on_event) => Some(loaded),
    };
    match loaded {
        Some(Ok((mut conn, tables))) => {
            // From here on the run always finishes: stopping halfway through
            // the swap would leave tables missing.
            on_event(Event::Phase("Replacing tables"));
            let result = replace_tables(&mut conn, &tables, on_event).await;
            conn.disconnect().await.ok();
            match result {
                Ok(()) => Summary {
                    outcome: Outcome::Succeeded,
                    tables: tables.len(),
                    rows: tables.iter().map(|table| table.rows).sum(),
                    file: None,
                },
                Err(error) => failed(error),
            }
        }
        unfinished => {
            if locked.load(Ordering::Relaxed) {
                on_event(Event::Phase("Cleaning up"));
                if let Err(error) = clean_up(&destination).await {
                    on_event(Event::Warning(format!("Temporary tables were left behind: {}", describe(&error))));
                }
            }
            match unfinished {
                Some(Err(error)) => failed(error),
                _ => cancelled,
            }
        }
    }
}

/// Joins an error with its causes, leaving out causes it already quotes, as
/// the MySQL driver's errors do.
pub fn describe(error: &anyhow::Error) -> String {
    let mut text = String::new();
    for cause in error.chain().map(|cause| cause.to_string()) {
        if !text.contains(&cause) {
            if !text.is_empty() {
                text += ": ";
            }
            text += &cause;
        }
    }
    text
}

fn check_connections(source: &Connection, destination: &Connection) -> Result<()> {
    ensure!(
        destination.writable,
        "“{}” does not allow its tables to be replaced. Turn that on in the connection if it is a development database.",
        destination.name
    );
    ensure!(
        (source.id, &source.database) != (destination.id, &destination.database),
        "the source and the destination are the same database"
    );
    Ok(())
}

async fn load(
    request: &Request,
    source: &Database,
    destination: &Database,
    locked: &AtomicBool,
    on_event: OnEvent<'_>,
) -> Result<(Conn, Vec<StagedTable>)> {
    let mut from = source.connect_read_only().await.context("source")?;
    let mut to = destination.connect().await.context("destination")?;
    // As mysqldump does, plus dates such as February 31 that old data may hold.
    to.query_drop(
        "SET SESSION sql_mode = 'NO_AUTO_VALUE_ON_ZERO,ALLOW_INVALID_DATES', \
         foreign_key_checks = 0, unique_checks = 0",
    )
    .await?;

    // Two connections can reach the same database by different routes.
    ensure!(
        identity(&mut from).await? != identity(&mut to).await?,
        "the source and the destination are the same database"
    );
    ensure!(lock(&mut to, 0).await?, "another copy into this database is already running");
    locked.store(true, Ordering::Relaxed);
    drop_staging_tables(&mut to).await?;

    let selected = begin_reading(&mut from, &request.job, on_event).await?;
    check_views(&mut to, &selected).await?;
    let packet: Option<usize> = to.query_first("SELECT @@max_allowed_packet").await?;
    let batch_bytes = BATCH_BYTES.min(packet.unwrap_or(BATCH_BYTES) / 2);

    on_event(Event::Phase("Copying"));
    on_event(Event::Planned(selected.clone()));
    let mut staged = Vec::with_capacity(selected.len());
    for (index, table) in selected.iter().enumerate() {
        on_event(Event::TableStarted(index));
        let staging = format!("{STAGING_PREFIX}{index}");
        let mode = request.job.mode_for(&table.name);
        let table = load_table(&mut from, &mut to, &table.name, staging, mode, batch_bytes, on_event)
            .await
            .with_context(|| format!("table {}", table.name))?;
        on_event(Event::TableLoaded { index, rows: table.rows });
        staged.push(table);
    }
    from.disconnect().await.ok();
    Ok((to, staged))
}

/// Starts one snapshot for all tables, so related rows match each other, and
/// returns the tables the job selects.
pub(crate) async fn begin_reading(
    from: &mut Conn,
    job: &Job,
    on_event: OnEvent<'_>,
) -> Result<Vec<TableInfo>> {
    from.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ").await?;
    from.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY").await?;

    let available = list_tables(from).await?;
    let names: HashSet<&str> = available.iter().map(|table| table.name.as_str()).collect();
    for (name, mode) in &job.tables {
        if *mode != TableMode::Skip && !names.contains(name.as_str()) {
            on_event(Event::Warning(format!("Table {name} no longer exists on the source")));
        }
    }
    let selected: Vec<TableInfo> = available
        .iter()
        .filter(|table| job.mode_for(&table.name) != TableMode::Skip)
        .cloned()
        .collect();
    ensure!(!selected.is_empty(), "no table to copy");
    Ok(selected)
}

async fn load_table(
    from: &mut Conn,
    to: &mut Conn,
    name: &str,
    staging: String,
    mode: TableMode,
    batch_bytes: usize,
    on_event: OnEvent<'_>,
) -> Result<StagedTable> {
    let ddl = source_ddl(from, name).await?;
    let definition = staging_definition(&ddl, name, &staging)?;
    to.query_drop(definition.create).await.context("cannot create it on the destination")?;
    let triggers = source_triggers(from, name).await?;

    let mut rows = 0;
    if mode == TableMode::Full {
        let (select, insert) = row_queries(from, name, &staging).await?;
        let (sender, receiver) = mpsc::channel(3);
        let (read, written) = tokio::try_join!(
            read_rows(from, select, insert, batch_bytes, sender),
            write_rows(to, receiver, on_event),
        )?;
        ensure!(read == written, "{read} rows were read but {written} were written");
        rows = written;
    }
    Ok(StagedTable { name: name.into(), staging, deferred: definition.deferred, triggers, rows })
}

pub(crate) async fn source_ddl(from: &mut Conn, table: &str) -> Result<String> {
    let (_, ddl): (String, String) = from
        .query_first(format!("SHOW CREATE TABLE {}", quote_identifier(table)))
        .await?
        .context("it has disappeared")?;
    Ok(ddl)
}

/// The query for all rows of `table`, and the start of the statement that
/// inserts them into the table named `into`.
pub(crate) async fn row_queries(from: &mut Conn, table: &str, into: &str) -> Result<(String, String)> {
    // Generated columns are computed by the destination.
    let columns: Vec<String> = from
        .exec(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_schema = DATABASE() AND table_name = ? \
               AND COALESCE(generation_expression, '') = '' \
             ORDER BY ordinal_position",
            (table,),
        )
        .await?;
    let columns = columns.iter().map(|c| quote_identifier(c)).collect::<Vec<_>>().join(", ");
    Ok((
        format!("SELECT {columns} FROM {}", quote_identifier(table)),
        format!("INSERT INTO {} ({columns}) VALUES ", quote_identifier(into)),
    ))
}

pub(crate) struct Batch {
    pub statement: Vec<u8>,
    pub rows: u64,
}

/// Streams rows as `INSERT` statements of about `batch_bytes` each.
pub(crate) async fn read_rows(
    conn: &mut Conn,
    select: String,
    insert: String,
    batch_bytes: usize,
    sender: mpsc::Sender<Batch>,
) -> Result<u64> {
    let stopped = || anyhow!("writing stopped");
    let new_batch = || Batch { statement: insert.clone().into_bytes(), rows: 0 };

    // The binary protocol returns FLOAT values exactly; plain text rounds them.
    let mut result = conn.exec_iter(select, ()).await?;
    let encodings: Vec<Encoding> = result.columns_ref().iter().map(Encoding::of).collect();
    let mut total = 0;
    let mut batch = new_batch();
    while let Some(row) = result.next().await? {
        batch.statement.extend_from_slice(if batch.rows == 0 { b"(" } else { b",(" });
        for (index, encoding) in encodings.iter().enumerate() {
            if index > 0 {
                batch.statement.push(b',');
            }
            let value = row.as_ref(index).context("a column is missing from a row")?;
            push_literal(&mut batch.statement, value, *encoding);
        }
        batch.statement.push(b')');
        batch.rows += 1;
        total += 1;
        if batch.statement.len() >= batch_bytes {
            sender.send(std::mem::replace(&mut batch, new_batch())).await.map_err(|_| stopped())?;
        }
    }
    if batch.rows > 0 {
        sender.send(batch).await.map_err(|_| stopped())?;
    }
    Ok(total)
}

async fn write_rows(
    conn: &mut Conn,
    mut receiver: mpsc::Receiver<Batch>,
    on_event: OnEvent<'_>,
) -> Result<u64> {
    let mut written = 0;
    let mut warnings = 0;
    let mut example = String::new();
    while let Some(batch) = receiver.recv().await {
        let size = batch.statement.len();
        if let Err(error) = conn.query_drop(batch.statement).await {
            if error.to_string().contains("max_allowed_packet") {
                bail!(
                    "a row of about {} MB is larger than the destination accepts; raise its max_allowed_packet setting",
                    size.div_ceil(1_000_000)
                );
            }
            return Err(error.into());
        }
        written += conn.affected_rows();
        let new_warnings = u64::from(conn.get_warnings());
        if new_warnings > 0 && warnings == 0 {
            let first: Option<(String, u32, String)> = conn.query_first("SHOW WARNINGS LIMIT 1").await?;
            example = first.map(|(_, _, message)| message).unwrap_or_default();
        }
        warnings += new_warnings;
        on_event(Event::Rows(written));
    }
    if warnings > 0 {
        on_event(Event::Warning(format!(
            "MySQL reported {warnings} warning(s) while inserting rows, the first being: {example}"
        )));
    }
    Ok(written)
}

async fn replace_tables(
    conn: &mut Conn,
    tables: &[StagedTable],
    on_event: OnEvent<'_>,
) -> Result<()> {
    // Dropping before renaming, rather than renaming the old tables away,
    // keeps foreign keys in other tables pointing at the original names.
    let names = tables.iter().map(|t| quote_identifier(&t.name)).collect::<Vec<_>>().join(", ");
    conn.query_drop(format!("DROP TABLE IF EXISTS {names}")).await.context("cannot replace the tables")?;

    let rename = |table: &StagedTable| {
        format!("{} TO {}", quote_identifier(&table.staging), quote_identifier(&table.name))
    };
    let renames = tables.iter().map(rename).collect::<Vec<_>>().join(", ");
    if conn.query_drop(format!("RENAME TABLE {renames}")).await.is_err() {
        // One table can block them all, so save the others individually.
        let mut problems = Vec::new();
        for table in tables {
            if let Err(error) = conn.query_drop(format!("RENAME TABLE {}", rename(table))).await {
                problems.push(format!("{} (its new data is in {}): {error}", table.name, table.staging));
            }
        }
        if !problems.is_empty() {
            bail!("some tables were removed but could not be replaced: {}", problems.join("; "));
        }
    }

    // The data is in place now, so problems below are reported, not fatal.
    for table in tables {
        if !table.deferred.is_empty() {
            let additions =
                table.deferred.iter().map(|c| format!("ADD {c}")).collect::<Vec<_>>().join(", ");
            let statement = format!("ALTER TABLE {} {additions}", quote_identifier(&table.name));
            if let Err(error) = conn.query_drop(statement).await {
                on_event(Event::Warning(format!("Constraints of {} were not added: {error}", table.name)));
            }
        }
    }
    for table in tables {
        for trigger in &table.triggers {
            if let Err(error) = create_trigger(conn, trigger).await {
                on_event(Event::Warning(format!("Trigger {} was not created: {error}", trigger.name)));
            }
        }
    }
    Ok(())
}

pub(crate) async fn source_triggers(conn: &mut Conn, table: &str) -> Result<Vec<SourceTrigger>> {
    let names: Vec<String> = conn
        .exec(
            "SELECT trigger_name FROM information_schema.triggers \
             WHERE event_object_schema = DATABASE() AND event_object_table = ? \
             ORDER BY action_timing, event_manipulation, action_order",
            (table,),
        )
        .await?;
    let mut triggers = Vec::new();
    for name in names {
        let row: mysql_async::Row = conn
            .query_first(format!("SHOW CREATE TRIGGER {}", quote_identifier(&name)))
            .await?
            .with_context(|| format!("trigger {name} has disappeared"))?;
        let sql_mode = row.get::<String, _>(1).unwrap_or_default();
        let statement = row.get_opt::<String, _>(2).and_then(|text| text.ok());
        let statement = statement.with_context(|| format!("cannot read trigger {name}"))?;
        triggers.push(SourceTrigger { name, sql_mode, statement: without_definer(&statement) });
    }
    Ok(triggers)
}

async fn create_trigger(conn: &mut Conn, trigger: &SourceTrigger) -> mysql_async::Result<()> {
    conn.query_drop(format!("SET SESSION sql_mode = {}", quote_string(&trigger.sql_mode))).await?;
    conn.query_drop(&trigger.statement).await
}

async fn identity(conn: &mut Conn) -> Result<Option<String>> {
    Ok(conn
        .query_first("SELECT CONCAT_WS('|', @@hostname, @@port, @@datadir, LOWER(DATABASE()))")
        .await?)
}

/// Released by the server when the connection closes.
async fn lock(conn: &mut Conn, seconds: u32) -> Result<bool> {
    // Hashed because lock names are limited to 64 characters.
    let query = format!("SELECT GET_LOCK(CONCAT('copydb:', SHA2(LOWER(DATABASE()), 224)), {seconds})");
    Ok(conn.query_first::<Option<i64>, _>(query).await?.flatten() == Some(1))
}

/// A view with the name of a copied table could not be replaced later on.
async fn check_views(conn: &mut Conn, tables: &[TableInfo]) -> Result<()> {
    let views: HashSet<String> = conn
        .query_map(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = DATABASE() AND table_type <> 'BASE TABLE'",
            |name: String| name,
        )
        .await?
        .into_iter()
        .collect();
    if let Some(table) = tables.iter().find(|table| views.contains(&table.name)) {
        bail!("the destination has a view named {}, not a table", table.name);
    }
    Ok(())
}

async fn drop_staging_tables(conn: &mut Conn) -> Result<()> {
    let leftovers: Vec<String> = list_tables(conn)
        .await?
        .into_iter()
        .map(|table| table.name)
        .filter(|name| {
            name.strip_prefix(STAGING_PREFIX)
                .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|name| quote_identifier(&name))
        .collect();
    if !leftovers.is_empty() {
        conn.query_drop(format!("DROP TABLE IF EXISTS {}", leftovers.join(", "))).await?;
    }
    Ok(())
}

/// Uses a new connection, because the interrupted one may be mid-statement.
async fn clean_up(destination: &Database) -> Result<()> {
    let mut conn = destination.connect().await?;
    ensure!(lock(&mut conn, 30).await?, "the database is still busy");
    drop_staging_tables(&mut conn).await?;
    conn.disconnect().await.ok();
    Ok(())
}
