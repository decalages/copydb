//! Importing connections and jobs from a file or another client, and
//! exporting them.

use std::path::PathBuf;

use anyhow::Result;
use gpui_kit::{
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _,
        alert::Alert,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex, v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};

use super::{job_page::describe_tables, model::Model, options::count};
use crate::{
    config::{Job, save_password},
    copy::describe,
    transfer::{self, Candidate, Contents},
};

pub enum TransferEvent {
    /// Says what was done.
    Imported(String),
    Exported(PathBuf),
}

pub struct TransferPage {
    model: Entity<Model>,
    clients: Vec<(&'static str, PathBuf)>,
    found: Option<Found>,
    problem: Option<String>,
    work: Option<Task<()>>,
}

struct Found {
    origin: String,
    connections: Vec<Row<Candidate>>,
    jobs: Vec<Row<Job>>,
    skipped: Vec<String>,
}

struct Row<T> {
    item: T,
    /// Already in Copydb.
    known: bool,
    selected: bool,
}

impl<T> Row<T> {
    fn new(item: T, known: bool) -> Self {
        Self { item, known, selected: !known }
    }
}

impl EventEmitter<TransferEvent> for TransferPage {}

impl TransferPage {
    pub fn new(model: Entity<Model>) -> Self {
        Self { model, clients: transfer::installed_clients(), found: None, problem: None, work: None }
    }

    fn choose_file(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let origin = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            this.update(cx, |this, cx| this.open(origin, path, cx)).ok();
        })
        .detach();
    }

    fn open(&mut self, origin: String, path: PathBuf, cx: &mut Context<Self>) {
        self.found = None;
        self.problem = None;
        self.work = Some(cx.spawn(async move |this, cx| {
            // Off the main thread, as macOS may ask for permission first.
            let contents = cx.background_executor().spawn(async move { transfer::read(&path) }).await;
            this.update(cx, |this, cx| {
                this.work = None;
                match contents {
                    Ok(contents) => this.show(origin, contents, cx),
                    Err(error) => this.problem = Some(describe(&error)),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn show(&mut self, origin: String, contents: Contents, cx: &App) {
        let config = self.model.read(cx).config();
        self.found = Some(Found {
            origin,
            connections: contents
                .connections
                .into_iter()
                .map(|candidate| {
                    let known = config.connections.iter().any(|c| transfer::is_same(c, &candidate.connection));
                    Row::new(candidate, known)
                })
                .collect(),
            jobs: contents
                .jobs
                .into_iter()
                .map(|job| {
                    let known = config.job(job.id).is_some();
                    Row::new(job, known)
                })
                .collect(),
            skipped: contents.skipped,
        });
    }

    fn select_all(&mut self, selected: bool, cx: &mut Context<Self>) {
        if let Some(found) = &mut self.found {
            found.connections.iter_mut().for_each(|row| row.selected = selected && !row.known);
            found.jobs.iter_mut().for_each(|row| row.selected = selected && !row.known);
        }
        cx.notify();
    }

    fn import(&mut self, cx: &mut Context<Self>) {
        let Some(found) = &self.found else { return };
        let jobs: Vec<Job> =
            found.jobs.iter().filter(|row| row.selected).map(|row| row.item.clone()).collect();
        let needed = |id| jobs.iter().any(|job| job.source == id || job.destination.connection() == Some(id));
        let chosen: Vec<&Candidate> = found
            .connections
            .iter()
            .filter(|row| !row.known && (row.selected || needed(row.item.connection.id)))
            .map(|row| &row.item)
            .collect();
        let connections: Vec<_> = chosen.iter().map(|candidate| candidate.connection.clone()).collect();
        let passwords: Vec<_> = chosen
            .iter()
            .filter_map(|candidate| Some((candidate.connection.id, candidate.password.clone()?)))
            .collect();
        let mut summary = Vec::new();
        if !connections.is_empty() {
            summary.push(count(connections.len(), "connection"));
        }
        if !jobs.is_empty() {
            summary.push(count(jobs.len(), "job"));
        }
        let summary = format!("Imported {}", summary.join(" and "));

        let imported = self.model.update(cx, |model, cx| model.import(connections, jobs, cx));
        if let Err(error) = imported {
            self.problem = Some(describe(&error));
            return cx.notify();
        }
        self.work = Some(cx.spawn(async move |this, cx| {
            let stored = cx
                .background_executor()
                .spawn(async move { passwords.iter().try_for_each(|(id, password)| save_password(*id, password)) })
                .await;
            this.update(cx, |this, cx| {
                this.work = None;
                this.found = None;
                if let Err(error) = stored {
                    this.problem =
                        Some(format!("{summary}, but not all passwords: {}. Enter them yourself.", describe(&error)));
                    return cx.notify();
                }
                cx.emit(TransferEvent::Imported(summary));
            })
            .ok();
        }));
        cx.notify();
    }

    fn export(&mut self, cx: &mut Context<Self>) {
        let folder = dirs::document_dir().or_else(dirs::home_dir).unwrap_or_default();
        let chosen = cx.prompt_for_new_path(&folder, Some("Copydb.json"));
        let config = self.model.read(cx).config().clone();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let target = path.clone();
            let result: Result<()> =
                cx.background_executor().spawn(async move { transfer::export(&config, &target) }).await;
            this.update(cx, |this, cx| {
                this.problem = result.as_ref().err().map(describe);
                if result.is_ok() {
                    cx.emit(TransferEvent::Exported(path));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_found(&self, found: &Found, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, border, radius) = (theme.muted_foreground, theme.border, theme.radius);
        let row = |checkbox: Checkbox, details: String, notes: Vec<String>, last: bool| {
            v_flex()
                .px_3()
                .py_2()
                .when(!last, |this| this.border_b_1().border_color(border))
                .child(checkbox)
                .child(
                    v_flex()
                        .pl_6()
                        .text_sm()
                        .text_color(muted)
                        .child(details)
                        .children(notes),
                )
        };
        let connections = found.connections.iter().enumerate().map(|(index, entry)| {
            let candidate = &entry.item;
            let mut notes = if entry.known { vec!["Already in Copydb".into()] } else { candidate.notes.clone() };
            if candidate.connection.writable && !entry.known {
                notes.push("Jobs may replace tables here".into());
            }
            let checkbox = Checkbox::new(("connection", index))
                .label(candidate.connection.name.clone())
                .checked(entry.selected)
                .disabled(entry.known)
                .on_change(cx.listener(move |this, value: &bool, _, cx| {
                    if let Some(found) = &mut this.found {
                        found.connections[index].selected = *value;
                    }
                    cx.notify();
                }));
            row(checkbox, candidate.connection.address(), notes, index + 1 == found.connections.len())
        });
        let jobs = found.jobs.iter().enumerate().map(|(index, entry)| {
            let job = &entry.item;
            let checkbox = Checkbox::new(("job", index))
                .label(job.name.clone())
                .checked(entry.selected)
                .disabled(entry.known)
                .on_change(cx.listener(move |this, value: &bool, _, cx| {
                    if let Some(found) = &mut this.found {
                        found.jobs[index].selected = *value;
                    }
                    cx.notify();
                }));
            let notes = if entry.known { vec!["Already in Copydb".into()] } else { Vec::new() };
            let details = format!("{}, {}", describe_tables(job), job.schedule.describe());
            row(checkbox, details, notes, index + 1 == found.jobs.len())
        });
        let list = || v_flex().border_1().border_color(border).rounded(radius);
        let title = |text: &'static str| div().font_semibold().child(text);

        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().truncate().font_semibold().child(format!("Found in {}", found.origin)))
                    .child(Button::new("all").label("Select all").small().on_click(
                        cx.listener(|this, _, _, cx| this.select_all(true, cx)),
                    ))
                    .child(Button::new("none").label("Select none").small().on_click(
                        cx.listener(|this, _, _, cx| this.select_all(false, cx)),
                    )),
            )
            .when(found.connections.is_empty() && found.jobs.is_empty(), |this| {
                this.child(div().text_color(muted).child("There are no MySQL connections to import."))
            })
            .when(!found.connections.is_empty(), |this| this.child(list().children(connections)))
            .when(!found.jobs.is_empty(), |this| {
                this.child(title("Jobs"))
                    .child(div().text_sm().text_color(muted).child(
                        "Their connections are imported with them. Scheduled jobs start running here too.",
                    ))
                    .child(list().children(jobs))
            })
            .when(!found.skipped.is_empty(), |this| {
                this.child(
                    v_flex()
                        .text_sm()
                        .text_color(muted)
                        .child("Not possible to import:")
                        .children(found.skipped.clone()),
                )
            })
            .into_any_element()
    }
}

impl Render for TransferPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let busy = self.work.is_some();
        let config = self.model.read(cx).config();
        let nothing_to_export = config.connections.is_empty() && config.jobs.is_empty();
        let selected = self.found.as_ref().map_or(0, |found| {
            found.connections.iter().filter(|row| row.selected).count()
                + found.jobs.iter().filter(|row| row.selected).count()
        });
        let section = |title: &'static str, text: &'static str| {
            v_flex()
                .gap_1()
                .child(div().font_semibold().child(title))
                .child(div().text_sm().text_color(muted).child(text))
        };
        let clients = self.clients.iter().map(|(name, path)| {
            let (name, path) = (*name, path.clone());
            Button::new(SharedString::from(format!("from-{name}")))
                .label(name)
                .disabled(busy)
                .on_click(cx.listener(move |this, _, _, cx| this.open(name.into(), path.clone(), cx)))
        });
        let import = v_flex()
            .gap_3()
            .child(section(
                "Import",
                "Add connections from HeidiSQL, Sequel Ace, Sequel Pro, TablePlus, DBeaver or MySQL Workbench, or a file exported from Copydb.",
            ))
            .child(
                h_flex().flex_wrap().gap_2().children(clients).child(
                    Button::new("choose-file")
                        .label("Choose file…")
                        .loading(busy)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.choose_file(cx))),
                ),
            );
        let export = v_flex()
            .gap_3()
            .items_start()
            .child(section(
                "Export",
                "Save all connections and jobs to a file, to keep or to import on another computer. Passwords are not included.",
            ))
            .child(
                Button::new("export")
                    .label("Export…")
                    .disabled(nothing_to_export)
                    .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
            );
        let found = self.found.as_ref().map(|found| self.render_found(found, cx));
        let importing = found.is_some();

        v_flex()
            .size_full()
            .child(
                v_flex().id("transfer").flex_1().min_h_0().overflow_y_scroll().p_6().gap_6()
                    .child(div().text_xl().font_semibold().child("Import and export"))
                    .child(import)
                    .children(self.problem.clone().map(|problem| Alert::error("problem", problem)))
                    .children(found)
                    .when(!importing, |this| this.child(export)),
            )
            .when(importing, |this| {
                this.child(
                    h_flex().px_6().py_4().gap_2().border_t_1().border_color(border)
                        .child(div().flex_1())
                        .child(Button::new("close").label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                            this.found = None;
                            cx.notify();
                        })))
                        .child(
                            Button::new("import")
                                .label(if selected == 0 { "Import".into() } else { format!("Import {selected}") })
                                .primary()
                                .loading(busy)
                                .disabled(busy || selected == 0)
                                .on_click(cx.listener(|this, _, _, cx| this.import(cx))),
                        ),
                )
            })
    }
}
