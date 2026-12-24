use std::{collections::BTreeMap, ops::Range, path::PathBuf};

use anyhow::{Context as _, Result, ensure};
use chrono::{Local, NaiveTime, Weekday};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Sizable as _, StyledExt as _,
        alert::Alert,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        form::{Field, Form},
        h_flex,
        input::{Input, InputState},
        searchable_list::SearchableVec,
        select::{Select, SelectEvent, SelectState},
        spinner::Spinner,
        switch::Switch,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use uuid::Uuid;

use super::{
    connection_form::FormEvent,
    model::Model,
    options::{Choice, Choices, choices, count, file_size, text_input, text_of, thousands},
};
use crate::{
    backup::file_stem,
    config::{BackupFolder, Connection, Destination, Job, TableMode, load_password},
    copy::describe,
    db::{self, Found, ServerCheck, TableInfo},
    schedule::{Schedule, day_name},
    service,
};

const DAYS: [Weekday; 7] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
    Weekday::Sat,
    Weekday::Sun,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Repeat {
    Manual,
    Minutes,
    Hours,
    Daily,
    Weekdays,
    Weekly,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Connection(Uuid),
    Backup,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Source,
    Destination,
}

type DatabaseSelect = SelectState<SearchableVec<Choice<String>>>;

/// The choice of a database, for connections that leave it to the job.
struct DatabaseChoice {
    select: Entity<DatabaseSelect>,
    list: DatabaseList,
    loading: Option<Task<()>>,
}

enum DatabaseList {
    /// No connection is chosen, or it names its database.
    NotNeeded,
    Loading,
    Failed(String),
    Ready,
}

impl DatabaseChoice {
    fn new(window: &mut Window, cx: &mut App) -> Self {
        let select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::<Choice<String>>::new()), None, window, cx).searchable(true)
        });
        Self { select, list: DatabaseList::NotNeeded, loading: None }
    }

    fn fill(&self, names: Vec<String>, selected: Option<String>, window: &mut Window, cx: &mut App) {
        let items: Vec<_> =
            names.into_iter().map(|name| Choice { title: name.clone().into(), value: name }).collect();
        self.select.update(cx, |select, cx| {
            select.set_items(SearchableVec::new(items), window, cx);
            match selected {
                Some(selected) => select.set_selected_value(&selected, window, cx),
                None => select.set_selected_index(None, window, cx),
            }
        });
    }

    fn selected(&self, cx: &App) -> Option<String> {
        self.select.read(cx).selected_value().cloned()
    }
}

/// Connects in the background, with the saved password.
fn check(connection: Connection) -> impl Future<Output = Result<ServerCheck>> {
    let check = service::runtime().spawn(async move {
        let password = tokio::task::spawn_blocking(move || load_password(connection.id)).await??;
        db::check(&connection, password.as_deref()).await
    });
    async { check.await.map_err(anyhow::Error::from).flatten() }
}

enum SourceTables {
    NoSource,
    NoDatabase,
    Loading,
    Failed(String),
    Ready(Vec<TableInfo>),
}

pub struct JobForm {
    model: Entity<Model>,
    /// The saved job, when editing one.
    existing: Option<Job>,
    id: Uuid,
    name: Entity<InputState>,
    source: Entity<Choices<Uuid>>,
    source_database: DatabaseChoice,
    destination: Entity<Choices<Target>>,
    destination_database: DatabaseChoice,
    backup_folder: Entity<InputState>,
    keep: Entity<InputState>,
    repeat: Entity<Choices<Repeat>>,
    interval: Entity<InputState>,
    time: Entity<InputState>,
    day: Entity<Choices<Weekday>>,
    tables: BTreeMap<String, TableMode>,
    include_new_tables: bool,
    source_tables: SourceTables,
    filter: Entity<InputState>,
    problem: Option<String>,
    loading: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<FormEvent> for JobForm {}

impl JobForm {
    pub fn new(
        model: Entity<Model>,
        existing: Option<Job>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let connections = model.read(cx).config().connections.clone();
        let schedule = existing.as_ref().map(|job| job.schedule.clone()).unwrap_or_default();
        let (mut interval, mut time, mut day) = (30, NaiveTime::from_hms_opt(7, 0, 0).unwrap(), Weekday::Mon);
        let repeat = match schedule {
            Schedule::Manual => Repeat::Manual,
            Schedule::Every { minutes } if minutes % 60 == 0 => {
                interval = minutes / 60;
                Repeat::Hours
            }
            Schedule::Every { minutes } => {
                interval = minutes;
                Repeat::Minutes
            }
            Schedule::Daily { time: at } => {
                time = at;
                Repeat::Daily
            }
            Schedule::Weekdays { time: at } => {
                time = at;
                Repeat::Weekdays
            }
            Schedule::Weekly { day: on, time: at } => {
                (day, time) = (on, at);
                Repeat::Weekly
            }
        };
        let repeats = [
            ("Only manually", Repeat::Manual),
            ("Every few minutes", Repeat::Minutes),
            ("Every few hours", Repeat::Hours),
            ("Every day", Repeat::Daily),
            ("Monday to Friday", Repeat::Weekdays),
            ("Every week", Repeat::Weekly),
        ];

        let name = existing.as_ref().map(|job| job.name.clone()).unwrap_or_default();
        let source = choices(
            connections.iter().map(|c| (c.name.clone(), c.id)),
            existing.as_ref().map(|job| &job.source),
            window,
            cx,
        );
        let writable: Vec<_> = connections.iter().filter(|c| c.writable).collect();
        let only_writable = match writable[..] {
            [only] => Some(Target::Connection(only.id)),
            _ => None,
        };
        let (selected, folder) = match existing.as_ref().map(|job| job.destination.clone()) {
            Some(Destination::Connection(id)) => (Some(Target::Connection(id)), None),
            Some(Destination::Folder(folder)) => (Some(Target::Backup), Some(folder)),
            None => (only_writable, None),
        };
        let keep = folder.as_ref().and_then(|folder| folder.keep);
        let folder = folder.map(|folder| folder.path.display().to_string()).unwrap_or_default();
        let destination = choices(
            writable
                .iter()
                .map(|c| (c.name.clone(), Target::Connection(c.id)))
                .chain([("Zipped backup file".to_string(), Target::Backup)]),
            selected.as_ref(),
            window,
            cx,
        );
        let repeat = choices(repeats, Some(&repeat), window, cx);
        let filter = text_input("", "Filter tables", window, cx);
        let source_database = DatabaseChoice::new(window, cx);
        let destination_database = DatabaseChoice::new(window, cx);
        let subscriptions = vec![
            cx.subscribe_in(&source, window, |this, _, _: &SelectEvent<Vec<Choice<Uuid>>>, window, cx| {
                this.load_databases(Side::Source, window, cx);
            }),
            cx.subscribe_in(&destination, window, |this, _, _: &SelectEvent<Vec<Choice<Target>>>, window, cx| {
                this.load_databases(Side::Destination, window, cx);
            }),
            cx.subscribe(
                &source_database.select,
                |this, _, _: &SelectEvent<SearchableVec<Choice<String>>>, cx| this.load_tables(cx),
            ),
            cx.observe(&repeat, |_, _, cx| cx.notify()),
            cx.observe(&filter, |_, _, cx| cx.notify()),
        ];

        let mut this = Self {
            model,
            id: existing.as_ref().map_or_else(Uuid::new_v4, |job| job.id),
            name: text_input(name, "Refresh dev from production", window, cx),
            source,
            source_database,
            destination,
            destination_database,
            backup_folder: text_input(folder, "Choose a folder", window, cx),
            keep: text_input(keep.map(|n| n.to_string()).unwrap_or_default(), "All", window, cx),
            repeat,
            interval: text_input(interval.to_string(), "", window, cx),
            time: text_input(time.format("%H:%M").to_string(), "07:00", window, cx),
            day: choices(DAYS.map(|day| (day_name(day), day)), Some(&day), window, cx),
            tables: existing.as_ref().map(|job| job.tables.clone()).unwrap_or_default(),
            include_new_tables: existing.as_ref().is_some_and(|job| job.include_new_tables),
            existing,
            source_tables: SourceTables::NoSource,
            filter,
            problem: None,
            loading: None,
            _subscriptions: subscriptions,
        };
        this.load_databases(Side::Source, window, cx);
        this.load_databases(Side::Destination, window, cx);
        this
    }

    fn connection(&self, side: Side, cx: &App) -> Option<Connection> {
        let id = match side {
            Side::Source => self.source.read(cx).selected_value().copied(),
            Side::Destination => match self.destination.read(cx).selected_value() {
                Some(Target::Connection(id)) => Some(*id),
                _ => None,
            },
        };
        self.model.read(cx).config().connection(id?).cloned()
    }

    fn database_choice(&self, side: Side) -> &DatabaseChoice {
        match side {
            Side::Source => &self.source_database,
            Side::Destination => &self.destination_database,
        }
    }

    fn database_choice_mut(&mut self, side: Side) -> &mut DatabaseChoice {
        match side {
            Side::Source => &mut self.source_database,
            Side::Destination => &mut self.destination_database,
        }
    }

    /// Follows a change of connection.
    fn load_databases(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let connection = self.connection(side, cx).filter(|connection| connection.database.is_empty());
        // Offered at once, so that a saved job can be edited while its server
        // cannot be reached.
        let saved = connection.as_ref().zip(self.existing.as_ref()).and_then(|(connection, job)| match side {
            Side::Source if job.source == connection.id => job.source_database.clone(),
            Side::Destination if job.destination.connection() == Some(connection.id) => {
                job.destination_database.clone()
            }
            _ => None,
        });
        let choice = self.database_choice_mut(side);
        choice.fill(saved.iter().cloned().collect(), saved, window, cx);
        // Replacing the task drops the answer for a previous connection.
        (choice.list, choice.loading) = match connection {
            None => (DatabaseList::NotNeeded, None),
            Some(connection) => {
                let check = check(connection);
                let task = cx.spawn_in(window, async move |this, cx| {
                    let result = check.await;
                    this.update_in(cx, |this, window, cx| this.show_databases(side, result, window, cx)).ok();
                });
                (DatabaseList::Loading, Some(task))
            }
        };
        if side == Side::Source {
            self.load_tables(cx);
        }
        cx.notify();
    }

    fn show_databases(
        &mut self,
        side: Side,
        result: Result<ServerCheck>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let choice = self.database_choice_mut(side);
        let before = choice.selected(cx);
        match result {
            Ok(ServerCheck { found: Found::Databases(names), .. }) => {
                let selected = match (&before, &names[..]) {
                    (None, [only]) => Some(only.clone()),
                    _ => before.clone(),
                };
                choice.list = DatabaseList::Ready;
                choice.fill(names, selected, window, cx);
            }
            Ok(_) => {}
            Err(error) => choice.list = DatabaseList::Failed(describe(&error)),
        }
        if side == Side::Source && choice.selected(cx) != before {
            self.load_tables(cx);
        }
        cx.notify();
    }

    /// The job's own choice, which only exists for connections without a database.
    fn read_database(&self, side: Side, cx: &App) -> Result<Option<String>> {
        let needed = self.connection(side, cx).is_some_and(|connection| connection.database.is_empty());
        if !needed {
            return Ok(None);
        }
        let missing = match side {
            Side::Source => "Choose the database to copy from.",
            Side::Destination => "Choose the database to copy to.",
        };
        self.database_choice(side).selected(cx).context(missing).map(Some)
    }

    fn load_tables(&mut self, cx: &mut Context<Self>) {
        self.loading = None;
        let Some(connection) = self.connection(Side::Source, cx) else {
            self.source_tables = SourceTables::NoSource;
            return cx.notify();
        };
        let chosen = self.source_database.selected(cx);
        let Ok(connection) = connection.with_database(chosen.as_deref()) else {
            self.source_tables = SourceTables::NoDatabase;
            return cx.notify();
        };
        let check = check(connection);
        self.source_tables = SourceTables::Loading;
        // Replacing the task drops the answer for a previously chosen source.
        self.loading = Some(cx.spawn(async move |this, cx| {
            let result = check.await;
            this.update(cx, |this, cx| {
                this.source_tables = match result {
                    Ok(ServerCheck { found: Found::Tables(tables), .. }) => SourceTables::Ready(tables),
                    Ok(_) => SourceTables::NoDatabase,
                    Err(error) => SourceTables::Failed(describe(&error)),
                };
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn mode(&self, table: &str) -> TableMode {
        self.tables.get(table).copied().unwrap_or(TableMode::Skip)
    }

    fn visible_tables(&self, cx: &App) -> Vec<&TableInfo> {
        let SourceTables::Ready(tables) = &self.source_tables else { return Vec::new() };
        let filter = text_of(&self.filter, cx).to_lowercase();
        tables.iter().filter(|table| table.name.to_lowercase().contains(&filter)).collect()
    }

    /// Applies to the tables the filter shows.
    fn select_visible(&mut self, selected: bool, cx: &mut Context<Self>) {
        let names: Vec<String> = self.visible_tables(cx).iter().map(|table| table.name.clone()).collect();
        for name in names {
            let mode = match (selected, self.mode(&name)) {
                (false, _) => TableMode::Skip,
                (true, TableMode::Skip) => TableMode::Full,
                (true, mode) => mode,
            };
            self.tables.insert(name, mode);
        }
        cx.notify();
    }

    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(path) = paths.first().map(|path| path.display().to_string()) else { return };
            this.update_in(cx, |this, window, cx| {
                this.backup_folder.update(cx, |input, cx| input.set_value(path, window, cx));
            })
            .ok();
        })
        .detach();
    }

    fn read_destination(&self, cx: &App) -> Result<Destination> {
        let chosen = self.destination.read(cx).selected_value().copied();
        if let Target::Connection(id) = chosen.context("Choose where to copy the tables to.")? {
            return Ok(Destination::Connection(id));
        }
        let typed = text_of(&self.backup_folder, cx);
        ensure!(!typed.is_empty(), "Choose a backup folder.");
        let path = match (typed.strip_prefix("~/"), dirs::home_dir()) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => PathBuf::from(typed),
        };
        ensure!(path.is_absolute(), "The backup folder must be a full path.");
        ensure!(path.is_dir(), "The backup folder does not exist.");
        let keep = match text_of(&self.keep, cx).as_str() {
            "" => None,
            text => Some(
                text.parse::<usize>()
                    .ok()
                    .filter(|number| *number > 0)
                    .context("The number of backups to keep must be 1 or more, or empty to keep all.")?,
            ),
        };
        Ok(Destination::Folder(BackupFolder { path, keep }))
    }

    fn read_schedule(&self, cx: &App) -> Result<Schedule> {
        let interval = |largest: u32| {
            text_of(&self.interval, cx)
                .parse::<u32>()
                .ok()
                .filter(|number| (1..=largest).contains(number))
                .with_context(|| format!("The interval must be a number from 1 to {largest}."))
        };
        let time = || {
            NaiveTime::parse_from_str(&text_of(&self.time, cx), "%H:%M")
                .context("The time must look like 07:30.")
        };
        Ok(match self.repeat.read(cx).selected_value().copied().unwrap_or(Repeat::Manual) {
            Repeat::Manual => Schedule::Manual,
            Repeat::Minutes => Schedule::Every { minutes: interval(1440)? },
            Repeat::Hours => Schedule::Every { minutes: interval(168)? * 60 },
            Repeat::Daily => Schedule::Daily { time: time()? },
            Repeat::Weekdays => Schedule::Weekdays { time: time()? },
            Repeat::Weekly => Schedule::Weekly {
                day: self.day.read(cx).selected_value().copied().unwrap_or(Weekday::Mon),
                time: time()?,
            },
        })
    }

    fn read(&self, cx: &App) -> Result<Job> {
        let name = text_of(&self.name, cx);
        ensure!(!name.is_empty(), "Name is required.");
        // Compared as file names, because old backups are recognised by them.
        let same_name = |job: &&Job| {
            job.id != self.id && file_stem(&job.name).to_lowercase() == file_stem(&name).to_lowercase()
        };
        if let Some(other) = self.model.read(cx).config().jobs.iter().find(same_name) {
            anyhow::bail!("The name is too similar to the job “{}”.", other.name);
        }
        let source = self.source.read(cx).selected_value().copied().context("Choose a source.")?;
        let destination = self.read_destination(cx)?;
        let source_database = self.read_database(Side::Source, cx)?;
        let destination_database = self.read_database(Side::Destination, cx)?;
        ensure!(
            destination.connection() != Some(source) || source_database != destination_database,
            "The source and the destination must be different."
        );
        let schedule = self.read_schedule(cx)?;

        let mut tables = self.tables.clone();
        if let SourceTables::Ready(available) = &self.source_tables {
            // Record a choice for every table that exists now, so that only
            // tables created later count as new.
            tables = available.iter().map(|table| (table.name.clone(), self.mode(&table.name))).collect();
        }
        ensure!(
            self.include_new_tables || tables.values().any(|mode| *mode != TableMode::Skip),
            "Select at least one table."
        );

        let scheduled_since = match &self.existing {
            Some(existing) if existing.schedule == schedule => existing.scheduled_since,
            _ => Local::now(),
        };
        Ok(Job {
            id: self.id,
            name,
            source,
            source_database,
            destination,
            destination_database,
            tables,
            include_new_tables: self.include_new_tables,
            schedule,
            scheduled_since,
        })
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let saved =
            self.read(cx).and_then(|job| self.model.update(cx, |model, cx| model.save_job(job, cx)));
        match saved {
            Ok(()) => cx.emit(FormEvent::Saved(self.id)),
            Err(error) => {
                self.problem = Some(describe(&error));
                cx.notify();
            }
        }
    }

    fn render_rows(&mut self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>) -> Vec<Div> {
        let muted = cx.theme().muted_foreground;
        self.visible_tables(cx)
            .get(range)
            .unwrap_or_default()
            .iter()
            .map(|table| {
                let mode = self.mode(&table.name);
                let set_mode = |name: String, on: TableMode, off: TableMode| {
                    cx.listener(move |this: &mut Self, value: &bool, _, cx| {
                        this.tables.insert(name.clone(), if *value { on } else { off });
                        cx.notify();
                    })
                };
                h_flex()
                    .w_full()
                    .h(px(34.))
                    .px_3()
                    .gap_4()
                    .child(
                        div().flex_1().min_w_0().child(
                            Checkbox::new(SharedString::from(format!("table-{}", table.name)))
                                .label(table.name.clone())
                                .checked(mode != TableMode::Skip)
                                .on_change(set_mode(table.name.clone(), TableMode::Full, TableMode::Skip)),
                        ),
                    )
                    .child(div().w(px(150.)).when(mode != TableMode::Skip, |this| {
                        this.child(
                            Checkbox::new(SharedString::from(format!("structure-{}", table.name)))
                                .label("Structure only")
                                .checked(mode == TableMode::StructureOnly)
                                .on_change(set_mode(
                                    table.name.clone(),
                                    TableMode::StructureOnly,
                                    TableMode::Full,
                                )),
                        )
                    }))
                    .child(
                        div().w(px(120.)).text_sm().text_right().text_color(muted)
                            .child(format!("~{} rows", thousands(table.rows))),
                    )
                    .child(
                        div().w(px(70.)).text_sm().text_right().text_color(muted).child(file_size(table.bytes)),
                    )
            })
            .collect()
    }

    /// Shown under the connection, when it does not name a database.
    fn render_database(&self, side: Side, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let choice = self.database_choice(side);
        let (label, retry) = match side {
            Side::Source => ("Database to copy from", "retry-source-databases"),
            Side::Destination => ("Database to copy to", "retry-destination-databases"),
        };
        let (hint, problem) = match &choice.list {
            DatabaseList::NotNeeded => return None,
            DatabaseList::Loading => ("Loading databases", None),
            DatabaseList::Failed(reason) => ("No databases", Some(reason.clone())),
            DatabaseList::Ready => ("Choose a database", None),
        };
        let select = Select::new(&choice.select)
            .accessibility_label(label)
            .placeholder(hint)
            .search_placeholder("Search databases");
        let problem = problem.map(|reason| {
            h_flex()
                .gap_2()
                .items_start()
                .child(div().flex_1().min_w_0().text_sm().text_color(cx.theme().danger).child(reason))
                .child(Button::new(retry).label("Try again").small().on_click(
                    cx.listener(move |this, _, window, cx| this.load_databases(side, window, cx)),
                ))
        });
        Some(v_flex().w_full().gap_2().child(select).children(problem))
    }

    fn render_tables(&self, cx: &mut Context<Self>) -> AnyElement {
        let message = |content: AnyElement| {
            v_flex().size_full().items_center().justify_center().gap_3().p_4()
                .text_color(cx.theme().muted_foreground).child(content).into_any_element()
        };
        match &self.source_tables {
            SourceTables::NoSource => message("Choose a source to see its tables.".into_any_element()),
            SourceTables::NoDatabase => message("Choose a database to see its tables.".into_any_element()),
            SourceTables::Loading => {
                message(h_flex().gap_2().child(Spinner::new()).child("Loading tables").into_any_element())
            }
            SourceTables::Failed(reason) => message(
                v_flex()
                    .gap_3()
                    .items_center()
                    .child(Alert::error("tables-problem", reason.clone()))
                    .child(
                        Button::new("retry")
                            .label("Try again")
                            .on_click(cx.listener(|this, _, _, cx| this.load_tables(cx))),
                    )
                    .into_any_element(),
            ),
            SourceTables::Ready(tables) if tables.is_empty() => {
                message("The source has no tables.".into_any_element())
            }
            SourceTables::Ready(_) => {
                uniform_list("tables", self.visible_tables(cx).len(), cx.processor(Self::render_rows))
                    .size_full()
                    .into_any_element()
            }
        }
    }
}

impl Render for JobForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, radius) = (theme.border, theme.muted_foreground, theme.radius);
        let repeat = self.repeat.read(cx).selected_value().copied().unwrap_or(Repeat::Manual);
        let to_backup = self.destination.read(cx).selected_value() == Some(&Target::Backup);
        let only_backups = !self.model.read(cx).config().connections.iter().any(|c| c.writable);

        let schedule = h_flex()
            .gap_2()
            .child(div().w(px(200.)).child(Select::new(&self.repeat).accessibility_label("Schedule")))
            .when(matches!(repeat, Repeat::Minutes | Repeat::Hours), |this| {
                this.child("every")
                    .child(div().w(px(80.)).child(Input::new(&self.interval).aria_label("Interval")))
                    .child(if repeat == Repeat::Hours { "hours" } else { "minutes" })
            })
            .when(repeat == Repeat::Weekly, |this| {
                this.child("on")
                    .child(div().w(px(140.)).child(Select::new(&self.day).accessibility_label("Day")))
            })
            .when(matches!(repeat, Repeat::Daily | Repeat::Weekdays | Repeat::Weekly), |this| {
                this.child("at").child(div().w(px(80.)).child(Input::new(&self.time).aria_label("Time")))
            });

        let connection_and_database = |connection: AnyElement, database: Option<AnyElement>| {
            v_flex().w_full().gap_2().child(connection).children(database)
        };
        let source_database = self.render_database(Side::Source, cx).map(IntoElement::into_any_element);
        let destination_database = self.render_database(Side::Destination, cx).map(IntoElement::into_any_element);

        let fields = Form::new()
            .columns(2)
            .child(Field::new().label("Name").col_span(2).child(Input::new(&self.name).aria_label("Name")))
            .child(Field::new().label("Copy from").child(connection_and_database(
                Select::new(&self.source)
                    .accessibility_label("Copy from")
                    .placeholder("Choose a connection")
                    .into_any_element(),
                source_database,
            )))
            .child(
                Field::new()
                    .label("Copy to")
                    .child(connection_and_database(
                        Select::new(&self.destination)
                            .accessibility_label("Copy to")
                            .placeholder("Choose a connection or a file")
                            .into_any_element(),
                        destination_database,
                    ))
                    .when(only_backups && !to_backup, |field| {
                        field.description("No connection allows its tables to be replaced yet")
                    }),
            )
            .when(to_backup, |form| {
                form.child(
                    Field::new().label("Backup folder").child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.backup_folder).aria_label("Backup folder")),
                            )
                            .child(Button::new("choose-folder").label("Choose…").on_click(
                                cx.listener(|this, _, window, cx| this.choose_folder(window, cx)),
                            )),
                    ),
                )
                .child(
                    Field::new()
                        .label("Backups to keep")
                        .child(Input::new(&self.keep).aria_label("Backups to keep")),
                )
            })
            .child(
                Field::new()
                    .label("Schedule")
                    .col_span(2)
                    .child(schedule)
                    .when(repeat != Repeat::Manual, |field| {
                        field.description(if super::stays_without_window(cx) {
                            "Runs while Copydb is open, even with its window closed"
                        } else {
                            "Runs while Copydb is open"
                        })
                    }),
            );

        let selected = match &self.source_tables {
            SourceTables::Ready(tables) => {
                let selected = tables.iter().filter(|t| self.mode(&t.name) != TableMode::Skip).count();
                format!("{selected} of {} selected", count(tables.len(), "table"))
            }
            _ => String::new(),
        };
        let toolbar = h_flex()
            .gap_2()
            .child(div().font_semibold().child("Tables"))
            .child(div().text_sm().text_color(muted).child(selected))
            .child(div().flex_1())
            .child(div().w(px(200.)).child(
                Input::new(&self.filter).small().cleanable(true).aria_label("Filter tables"),
            ))
            .child(Button::new("all").label("Select all").small().on_click(
                cx.listener(|this, _, _, cx| this.select_visible(true, cx)),
            ))
            .child(Button::new("none").label("Select none").small().on_click(
                cx.listener(|this, _, _, cx| this.select_visible(false, cx)),
            ));

        let is_new = self.existing.is_none();
        let actions = h_flex()
            .gap_2()
            .when(!is_new, |this| {
                this.child(Button::new("delete").label("Delete…").ghost().icon(IconName::Trash).on_click(
                    cx.listener(|this, _, _, cx| cx.emit(FormEvent::DeleteRequested(this.id))),
                ))
            })
            .child(div().flex_1())
            .child(
                Button::new("close")
                    .label("Cancel")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Closed))),
            )
            .child(
                Button::new("save")
                    .label("Save")
                    .primary()
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            );

        v_flex()
            .size_full()
            .child(
                // Scrolls when the window is too low for the fields and a few tables.
                v_flex().id("fields").flex_1().min_h_0().overflow_y_scroll().p_6().gap_5()
                    .child(div().text_xl().font_semibold().child(if is_new { "New job" } else { "Edit job" }))
                    .child(div().flex_shrink_0().child(fields))
                    .child(
                        v_flex().flex_1().flex_shrink_0().min_h(px(260.)).gap_3()
                            .child(toolbar)
                            .child(
                                div().flex_1().min_h_0().border_1().border_color(border).rounded(radius)
                                    .overflow_hidden().child(self.render_tables(cx)),
                            )
                            .child(
                                Switch::new("include-new")
                                    .label("Also copy tables created on the source later")
                                    .checked(self.include_new_tables)
                                    .on_change(cx.listener(|this, value, _, cx| {
                                        this.include_new_tables = *value;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                v_flex().px_6().py_4().gap_3().border_t_1().border_color(border)
                    .children(self.problem.clone().map(|problem| Alert::error("problem", problem)))
                    .child(actions),
            )
    }
}
