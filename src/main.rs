use std::process::ExitCode;

use copydb::{
    config::{Outcome, Store, Trigger},
    copy::Event,
    program::{BACKGROUND, UPDATED},
    service, ui,
    update::{self, ADOPT},
};
use tokio_util::sync::CancellationToken;

const HELP: &str = "\
copydb              Open the app
copydb --background Open the app without its window
copydb list         List the saved jobs
copydb run <job>    Run a saved job by name, for use from cron or scripts";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let result = match arguments[..] {
        [] | [BACKGROUND | UPDATED, ..] => ui::run(&arguments),
        [ADOPT] => update::adopt_passwords(std::io::stdin()),
        ["list"] => list(),
        ["run", name] => return run(name),
        ["--version" | "-V"] => {
            println!("copydb {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["help" | "--help" | "-h"] => {
            println!("{HELP}");
            Ok(())
        }
        _ => {
            eprintln!("{HELP}");
            return ExitCode::from(2);
        }
    };
    report(result)
}

fn report(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("copydb: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn list() -> anyhow::Result<()> {
    for job in Store::open_default()?.load_config()?.jobs {
        println!("{}\t{}", job.name, job.schedule.describe());
    }
    Ok(())
}

fn run(name: &str) -> ExitCode {
    report(try_run(name))
}

fn try_run(name: &str) -> anyhow::Result<()> {
    let store = Store::open_default()?;
    let config = store.load_config()?;
    let matching: Vec<_> = config.jobs.iter().filter(|job| job.name == name).collect();
    let [job] = matching[..] else {
        anyhow::bail!("{} saved jobs are named {name:?}", matching.len());
    };

    let cancel = CancellationToken::new();
    let record = service::runtime().block_on(async {
        let on_interrupt = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                on_interrupt.cancel();
            }
        });
        let tables = std::sync::Mutex::new(Vec::new());
        service::run_job(&config, job, Trigger::CommandLine, &cancel, &|event| match event {
            Event::Phase(phase) => println!("{phase}"),
            Event::Planned(planned) => *tables.lock().unwrap() = planned,
            Event::TableLoaded { index, rows } => {
                println!("  {}: {rows} rows", tables.lock().unwrap()[index].name);
            }
            Event::Warning(warning) => eprintln!("warning: {warning}"),
            Event::TableStarted(_) | Event::Rows(_) => {}
        })
        .await
    });
    store.append_history(record.clone())?;
    match record.outcome {
        Outcome::Succeeded => {
            match &record.file {
                Some(file) => println!("Saved {} tables, {} rows to {}", record.tables, record.rows, file.display()),
                None => println!("Copied {} tables, {} rows", record.tables, record.rows),
            }
            Ok(())
        }
        Outcome::Cancelled => anyhow::bail!("cancelled; nothing was changed"),
        Outcome::Failed(reason) => anyhow::bail!("{reason}"),
    }
}
