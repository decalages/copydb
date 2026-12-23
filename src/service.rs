//! Running saved jobs, for both the app and the command line.

use std::sync::OnceLock;

use anyhow::{Context as _, Result};
use chrono::Local;
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

use crate::{
    config::{Config, Connection, Destination, Job, RunRecord, Trigger, load_password},
    copy::{self, Endpoint, Event, Request, Summary, Target},
};

/// The runtime for all network work; the interface has its own executor.
pub fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| Runtime::new().expect("cannot start the async runtime"))
}

/// Runs `job` to the end. Problems are part of the returned record.
pub async fn run_job(
    config: &Config,
    job: &Job,
    trigger: Trigger,
    cancel: &CancellationToken,
    on_event: &(dyn Fn(Event) + Send + Sync),
) -> RunRecord {
    let started = Local::now();
    let warnings = std::sync::Mutex::new(Vec::new());
    let summary = match prepare(config, job).await {
        Ok(request) => {
            copy::run(&request, cancel, &|event| {
                if let Event::Warning(warning) = &event {
                    warnings.lock().unwrap().push(warning.clone());
                }
                on_event(event);
            })
            .await
        }
        Err(error) => Summary::failed(&error),
    };
    RunRecord {
        job: job.id,
        trigger,
        started,
        finished: Local::now(),
        outcome: summary.outcome,
        tables: summary.tables,
        rows: summary.rows,
        warnings: warnings.into_inner().unwrap(),
        file: summary.file,
    }
}

async fn prepare(config: &Config, job: &Job) -> Result<Request> {
    let source = config
        .connection(job.source)
        .context("the source connection no longer exists")?
        .with_database(job.source_database.as_deref())?;
    let destination = match &job.destination {
        Destination::Connection(id) => {
            let connection =
                config.connection(*id).context("the destination connection no longer exists")?;
            Target::Database(endpoint(connection.with_database(job.destination_database.as_deref())?).await?)
        }
        Destination::Folder(folder) => Target::Folder(folder.clone()),
    };
    Ok(Request {
        job: job.clone(),
        source: endpoint(source).await?,
        destination,
    })
}

async fn endpoint(connection: Connection) -> Result<Endpoint> {
    let id = connection.id;
    // The keychain may wait for the user to allow access.
    let password = tokio::task::spawn_blocking(move || load_password(id)).await??;
    Ok(Endpoint { connection, password })
}
