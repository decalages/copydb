//! What the app knows and does, independent of any window.

use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use anyhow::{Result, ensure};
use chrono::{DateTime, Local};
use gpui_kit::*;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    config::{Config, Connection, Job, RunRecord, Settings, Store, Trigger},
    copy::Event,
    db::TableInfo,
    service, transfer,
};

const SCHEDULE_CHECK: Duration = Duration::from_secs(5);

pub struct Model {
    store: Store,
    config: Config,
    history: Vec<RunRecord>,
    running: Option<RunningJob>,
    queue: VecDeque<(Uuid, Trigger)>,
    /// Kept apart from the history, whose file may not be writable.
    last_started: HashMap<Uuid, DateTime<Local>>,
    quit_when_idle: bool,
    /// Set while a new version is being put in place.
    paused: bool,
    _scheduler: Task<()>,
}

pub struct RunningJob {
    pub job: Uuid,
    pub phase: &'static str,
    pub tables: Vec<TableProgress>,
    pub cancelling: bool,
    cancel: CancellationToken,
}

pub struct TableProgress {
    pub info: TableInfo,
    pub rows: u64,
    pub state: TableState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TableState {
    Waiting,
    Copying,
    Loaded,
}

pub enum ModelEvent {
    Finished(RunRecord),
    Problem(String),
    /// Asks the window to show the settings.
    SettingsRequested,
}

impl EventEmitter<ModelEvent> for Model {}

enum Message {
    Event(Event),
    Finished(Box<RunRecord>),
}

impl RunningJob {
    /// From 0 to 100, by estimated rows.
    pub fn percentage(&self) -> f32 {
        let weight = |table: &TableProgress| table.info.rows.max(1) as f32;
        let total: f32 = self.tables.iter().map(weight).sum();
        if total == 0. {
            return 0.;
        }
        let done: f32 = self
            .tables
            .iter()
            .map(|table| match table.state {
                TableState::Waiting => 0.,
                // The total is an estimate, so never claim to be finished early.
                TableState::Copying => (table.rows as f32).min(weight(table) * 0.98),
                TableState::Loaded => weight(table),
            })
            .sum();
        done / total * 100.
    }
}

impl Model {
    pub fn new(store: Store, config: Config, history: Vec<RunRecord>, cx: &mut Context<Self>) -> Self {
        let last_started = history.iter().map(|record| (record.job, record.started)).collect();
        let scheduler = cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |this, cx| this.start_due_jobs(cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(SCHEDULE_CHECK).await;
            }
        });
        Self {
            store,
            config,
            history,
            running: None,
            queue: VecDeque::new(),
            last_started,
            quit_when_idle: false,
            paused: false,
            _scheduler: scheduler,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn running(&self, job: Uuid) -> Option<&RunningJob> {
        self.running.as_ref().filter(|running| running.job == job)
    }

    pub fn is_queued(&self, job: Uuid) -> bool {
        self.queue.iter().any(|(queued, _)| *queued == job)
    }

    /// Whether no job is running or waiting.
    pub fn is_idle(&self) -> bool {
        self.running.is_none() && self.queue.is_empty()
    }

    fn is_active(&self, job: Uuid) -> bool {
        self.running(job).is_some() || self.is_queued(job)
    }

    /// Newest first.
    pub fn history_of(&self, job: Uuid) -> impl Iterator<Item = &RunRecord> {
        self.history.iter().rev().filter(move |record| record.job == job)
    }

    pub fn next_run(&self, job: &Job) -> Option<DateTime<Local>> {
        let since = match self.last_started.get(&job.id) {
            Some(started) => job.scheduled_since.max(*started),
            None => job.scheduled_since,
        };
        job.schedule.next_after(since)
    }

    /// Runs missed while the computer slept or the app was closed happen once,
    /// as soon as possible.
    fn start_due_jobs(&mut self, cx: &mut Context<Self>) {
        let now = Local::now();
        let due: Vec<Uuid> = self
            .config
            .jobs
            .iter()
            .filter(|job| !self.is_active(job.id) && self.next_run(job).is_some_and(|next| next <= now))
            .map(|job| job.id)
            .collect();
        for job in due {
            self.start(job, Trigger::Schedule, cx);
        }
    }

    /// Jobs run one at a time; others wait for their turn.
    pub fn start(&mut self, job: Uuid, trigger: Trigger, cx: &mut Context<Self>) {
        if self.is_active(job) || self.quit_when_idle || self.paused {
            return;
        }
        self.queue.push_back((job, trigger));
        self.start_next(cx);
        cx.notify();
    }

    fn start_next(&mut self, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let Some((id, trigger)) = self.queue.pop_front() else { return };
        let Some(job) = self.config.job(id).cloned() else { return self.start_next(cx) };

        let cancel = CancellationToken::new();
        self.last_started.insert(id, Local::now());
        self.running = Some(RunningJob {
            job: id,
            phase: "Starting",
            tables: Vec::new(),
            cancelling: false,
            cancel: cancel.clone(),
        });

        let (sender, mut receiver) = mpsc::unbounded_channel();
        let config = self.config.clone();
        service::runtime().spawn(async move {
            let on_event = |event| {
                sender.send(Message::Event(event)).ok();
            };
            let record = service::run_job(&config, &job, trigger, &cancel, &on_event).await;
            sender.send(Message::Finished(Box::new(record))).ok();
        });
        cx.spawn(async move |this, cx| {
            let mut messages = Vec::new();
            // Takes everything that is waiting, for one redraw per round.
            while receiver.recv_many(&mut messages, 256).await > 0 {
                let updated = this.update(cx, |this, cx| {
                    for message in messages.drain(..) {
                        this.receive(message, cx);
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn receive(&mut self, message: Message, cx: &mut Context<Self>) {
        match message {
            Message::Event(event) => {
                if let Some(running) = &mut self.running {
                    running.receive(event);
                }
            }
            Message::Finished(record) => {
                self.running = None;
                match self.store.append_history((*record).clone()) {
                    Ok(history) => self.history = history,
                    Err(error) => {
                        self.history.push((*record).clone());
                        cx.emit(ModelEvent::Problem(format!("{error:#}")));
                    }
                }
                cx.emit(ModelEvent::Finished(*record));
                if self.quit_when_idle {
                    cx.quit();
                }
                self.start_next(cx);
            }
        }
    }

    pub fn cancel(&mut self, job: Uuid, cx: &mut Context<Self>) {
        self.queue.retain(|(queued, _)| *queued != job);
        if let Some(running) = self.running.as_mut().filter(|running| running.job == job) {
            running.cancelling = true;
            running.cancel.cancel();
        }
        cx.notify();
    }

    pub fn cancel_all(&mut self) {
        self.queue.clear();
        if let Some(running) = &mut self.running {
            running.cancelling = true;
            running.cancel.cancel();
        }
    }

    /// Starts no more jobs until `resume`.
    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) {
        self.paused = false;
    }

    /// Lets a running copy clean up behind itself first.
    pub fn quit(&mut self, cx: &mut Context<Self>) {
        self.quit_when_idle = true;
        self.cancel_all();
        if self.running.is_none() {
            cx.quit();
        }
        cx.notify();
    }

    /// Adds the job, or replaces the one with the same id.
    pub fn save_job(&mut self, job: Job, cx: &mut Context<Self>) -> Result<()> {
        self.change(cx, |config| {
            match config.jobs.iter_mut().find(|existing| existing.id == job.id) {
                Some(existing) => *existing = job,
                None => config.jobs.push(job),
            }
            Ok(())
        })
    }

    pub fn delete_job(&mut self, id: Uuid, cx: &mut Context<Self>) -> Result<()> {
        ensure!(!self.is_active(id), "Wait for the job to finish, or cancel it, before deleting it.");
        self.change(cx, |config| {
            config.jobs.retain(|job| job.id != id);
            Ok(())
        })
    }

    /// Adds the connection, or replaces the one with the same id.
    pub fn save_connection(&mut self, connection: Connection, cx: &mut Context<Self>) -> Result<()> {
        self.change(cx, |config| config.save_connection(connection))
    }

    pub fn save_settings(&mut self, settings: Settings, cx: &mut Context<Self>) -> Result<()> {
        self.change(cx, |config| {
            config.settings = settings;
            Ok(())
        })
    }

    pub fn import(
        &mut self,
        connections: Vec<Connection>,
        jobs: Vec<Job>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.change(cx, |config| transfer::add(config, connections, jobs))
    }

    pub fn delete_connection(&mut self, id: Uuid, cx: &mut Context<Self>) -> Result<()> {
        self.change(cx, |config| {
            if let Some(job) = config.jobs.iter().find(|job| {
                job.source == id || job.destination.connection() == Some(id)
            }) {
                anyhow::bail!("The job “{}” uses this connection.", job.name);
            }
            config.connections.retain(|connection| connection.id != id);
            Ok(())
        })
    }

    /// Keeps the previous configuration if the new one cannot be saved.
    fn change(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut Config) -> Result<()>,
    ) -> Result<()> {
        let mut config = self.config.clone();
        edit(&mut config)?;
        self.store.save_config(&config)?;
        self.config = config;
        cx.notify();
        Ok(())
    }
}

impl RunningJob {
    fn receive(&mut self, event: Event) {
        match event {
            Event::Phase(phase) => self.phase = phase,
            Event::Planned(tables) => {
                self.tables = tables
                    .into_iter()
                    .map(|info| TableProgress { info, rows: 0, state: TableState::Waiting })
                    .collect();
            }
            Event::TableStarted(index) => {
                if let Some(table) = self.tables.get_mut(index) {
                    table.state = TableState::Copying;
                }
            }
            Event::Rows(rows) => {
                if let Some(table) = self.tables.iter_mut().find(|t| t.state == TableState::Copying) {
                    table.rows = rows;
                }
            }
            Event::TableLoaded { index, rows } => {
                if let Some(table) = self.tables.get_mut(index) {
                    table.rows = rows;
                    table.state = TableState::Loaded;
                }
            }
            // Shown with the finished run.
            Event::Warning(_) => {}
        }
    }
}
