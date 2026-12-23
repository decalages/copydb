//! One job: what it does, how it is going and how it went.

use chrono::{DateTime, Local};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _,
        alert::Alert,
        button::{Button, ButtonVariants as _},
        h_flex,
        progress::Progress,
        spinner::Spinner,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};

use super::{
    model::{Model, RunningJob, TableState},
    options::{count, thousands},
    root::RootView,
};
use crate::config::{Config, Destination, Job, Outcome, RunRecord, TableMode, Trigger};

pub fn render(job: &Job, model: &Model, cx: &Context<RootView>) -> AnyElement {
    let running = model.running(job.id);
    let queued = model.is_queued(job.id);
    let id = job.id;

    let header = h_flex()
        .gap_2()
        .child(div().flex_1().min_w_0().truncate().text_xl().font_semibold().child(job.name.clone()))
        .child(
            Button::new("edit")
                .label("Edit")
                .icon(IconName::Pencil)
                .disabled(running.is_some() || queued)
                .on_click(cx.listener(move |this, _, window, cx| this.edit_job(Some(id), window, cx))),
        )
        .child(if running.is_some() || queued {
            let cancelling = running.is_some_and(|running| running.cancelling);
            Button::new("cancel")
                .label(if cancelling { "Cancelling" } else { "Cancel" })
                .disabled(cancelling)
                .on_click(cx.listener(move |this, _, _, cx| this.cancel_job(id, cx)))
        } else {
            Button::new("run")
                .label(if job.destination.connection().is_some() { "Run now…" } else { "Run now" })
                .icon(IconName::Play)
                .primary()
                .on_click(cx.listener(move |this, _, window, cx| this.confirm_run(id, window, cx)))
        });

    v_flex()
        .id("job-page")
        .size_full()
        .overflow_y_scroll()
        .p_6()
        .gap_6()
        .child(header)
        .child(details(job, model, cx))
        .when(queued, |this| this.child(Alert::info("queued", "Waiting for another job to finish.")))
        .children(running.map(|running| progress(running, cx)))
        .child(history(job, model, cx))
        .into_any_element()
}

pub fn describe_tables(job: &Job) -> String {
    let with = |mode| job.tables.values().filter(|m| **m == mode).count();
    let (full, structure) = (with(TableMode::Full), with(TableMode::StructureOnly));
    let mut parts = Vec::new();
    if full > 0 {
        parts.push(count(full, "table"));
    }
    if structure > 0 {
        parts.push(format!("the structure of {}", count(structure, "table")));
    }
    if job.include_new_tables {
        parts.push("any new tables".into());
    }
    match parts.pop() {
        Some(last) if !parts.is_empty() => format!("{} and {last}", parts.join(", ")),
        Some(only) => only,
        None => "nothing".into(),
    }
}

fn details(job: &Job, model: &Model, cx: &App) -> impl IntoElement {
    let row = |label: &'static str, value: AnyElement| {
        h_flex()
            .items_start()
            .gap_4()
            .child(div().w(px(90.)).flex_none().text_color(cx.theme().muted_foreground).child(label))
            .child(div().flex_1().min_w_0().child(value))
    };
    let connection = |config: &Config, id, database: &Option<String>| match config.connection(id) {
        Some(connection) => v_flex()
            .child(connection.name.clone())
            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(
                match connection.with_database(database.as_deref()) {
                    Ok(connection) => connection.address(),
                    Err(_) => format!("{}, no database chosen", connection.address()),
                },
            ))
            .into_any_element(),
        None => "Deleted connection".into_any_element(),
    };
    let destination = match &job.destination {
        Destination::Connection(id) => connection(model.config(), *id, &job.destination_database),
        Destination::Folder(folder) => v_flex()
            .child("Zipped backup file")
            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(match folder.keep {
                Some(keep) => format!("{}, keeps the last {keep}", folder.path.display()),
                None => folder.path.display().to_string(),
            }))
            .into_any_element(),
    };
    let schedule = match model.next_run(job) {
        Some(next) => format!("{}, next {}", job.schedule.describe(), moment(next.max(Local::now()))),
        None => job.schedule.describe(),
    };
    v_flex()
        .gap_3()
        .child(row("From", connection(model.config(), job.source, &job.source_database)))
        .child(row("To", destination))
        .child(row("Copies", describe_tables(job).into_any_element()))
        .child(row("Schedule", schedule.into_any_element()))
}

fn progress(running: &RunningJob, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let loaded = running.tables.iter().filter(|table| table.state == TableState::Loaded).count();
    let rows = running.tables.iter().map(|table| {
        let (icon, detail) = match table.state {
            TableState::Waiting => (
                Icon::new(IconName::Circle).text_color(theme.muted_foreground).into_any_element(),
                String::new(),
            ),
            TableState::Copying => (
                Spinner::new().small().into_any_element(),
                format!("{} of ~{} rows", thousands(table.rows), thousands(table.info.rows)),
            ),
            TableState::Loaded => (
                Icon::new(IconName::CircleCheck).text_color(theme.success).into_any_element(),
                format!("{} rows", thousands(table.rows)),
            ),
        };
        h_flex()
            .h(px(28.))
            .gap_2()
            .child(div().w(px(18.)).flex_none().child(icon))
            .child(div().flex_1().min_w_0().truncate().child(table.info.name.clone()))
            .child(div().text_sm().text_color(theme.muted_foreground).child(detail))
    });
    v_flex()
        .gap_3()
        .child(
            h_flex()
                .child(div().flex_1().font_semibold().child(running.phase))
                .when(!running.tables.is_empty(), |this| {
                    this.child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format!("{loaded} of {}", count(running.tables.len(), "table"))),
                    )
                }),
        )
        .child(
            Progress::new("progress")
                .accessibility_label("Copy progress")
                .loading(running.tables.is_empty())
                .value(running.percentage()),
        )
        .child(v_flex().id("running-tables").max_h(px(260.)).overflow_y_scroll().children(rows))
}

fn history(job: &Job, model: &Model, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let records: Vec<&RunRecord> = model.history_of(job.id).take(20).collect();
    let empty = records.is_empty() && model.running(job.id).is_none();
    v_flex()
        .gap_2()
        .when(empty || !records.is_empty(), |this| {
            this.child(div().font_semibold().child("Recent runs"))
        })
        .when(empty, |this| {
            this.child(div().text_color(theme.muted_foreground).child("This job has not run yet."))
        })
        .children(records.into_iter().map(|record| run(record, cx)))
}

fn run(record: &RunRecord, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (icon, color, text) = match &record.outcome {
        Outcome::Succeeded => (
            IconName::CircleCheck,
            theme.success,
            format!(
                "{} {}, {} rows",
                if record.file.is_some() { "Saved" } else { "Copied" },
                count(record.tables, "table"),
                thousands(record.rows)
            ),
        ),
        Outcome::Failed(reason) => (IconName::CircleX, theme.danger, format!("Failed: {reason}")),
        Outcome::Cancelled => {
            (IconName::Ban, theme.muted_foreground, "Cancelled, nothing was changed".to_string())
        }
    };
    let trigger = match record.trigger {
        Trigger::Manual => "manual",
        Trigger::Schedule => "scheduled",
        Trigger::CommandLine => "command line",
    };
    h_flex()
        .items_start()
        .gap_3()
        .py_2()
        .border_t_1()
        .border_color(theme.border)
        .child(div().pt_1().flex_none().child(Icon::new(icon).text_color(color)))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(text)
                .children(record.file.clone().map(|file| {
                    let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let shown = SharedString::from(format!("show-{}", file.display()));
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(div().min_w_0().truncate().child(name))
                        .map(|this| {
                            // Checked while drawing: only a few rows, and older backups get removed.
                            if !file.exists() {
                                return this.child("(removed)");
                            }
                            this.child(
                                Button::new(shown)
                                    .label(if cfg!(target_os = "macos") {
                                        "Show in Finder"
                                    } else {
                                        "Show in folder"
                                    })
                                    .xsmall()
                                    .on_click(move |_, _, cx| cx.reveal_path(&file)),
                            )
                        })
                }))
                .children(record.warnings.iter().map(|warning| {
                    div().text_sm().text_color(theme.warning).child(format!("Warning: {warning}"))
                })),
        )
        .child(
            v_flex()
                .flex_none()
                .items_end()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(moment(record.started))
                .child(format!("{trigger}, {}", duration(record))),
        )
}

fn moment(at: DateTime<Local>) -> String {
    let days = (at.date_naive() - Local::now().date_naive()).num_days();
    match days {
        0 => format!("today at {}", at.format("%H:%M")),
        1 => format!("tomorrow at {}", at.format("%H:%M")),
        -1 => format!("yesterday at {}", at.format("%H:%M")),
        _ => at.format("%a %-d %b at %H:%M").to_string(),
    }
}

fn duration(record: &RunRecord) -> String {
    let elapsed = record.finished - record.started;
    match elapsed.num_seconds() {
        seconds if seconds < 10 => format!("{:.1} s", elapsed.num_milliseconds() as f64 / 1000.),
        seconds if seconds < 60 => format!("{seconds} s"),
        seconds => format!("{} min {} s", seconds / 60, seconds % 60),
    }
}
