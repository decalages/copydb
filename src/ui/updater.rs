//! Looks for updates in the background and installs them.

use std::{collections::BTreeMap, time::Duration};

use anyhow::Result;
use gpui_kit::*;
use uuid::Uuid;

use super::model::Model;
use crate::{
    config::Updates,
    copy::describe,
    program::{BACKGROUND, UPDATED},
    service,
    update::{self, Prepared, Release},
};

const FIRST_CHECK: Duration = Duration::from_secs(10);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
const IDLE_CHECK: Duration = Duration::from_secs(5);

pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading(Release),
    /// Unpacked and tried out; what is left needs a restart.
    Ready { release: Release, prepared: Prepared, passwords: BTreeMap<Uuid, String> },
    Installing,
    Failed { reason: String, release: Option<Release> },
}

pub struct Updater {
    model: Entity<Model>,
    state: State,
    work: Option<Task<()>>,
    _schedule: Task<()>,
}

/// Runs blocking work off the main thread.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    service::runtime().spawn_blocking(work).await.map_err(anyhow::Error::from).flatten()
}

impl Updater {
    pub fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let schedule = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FIRST_CHECK).await;
            let mut since_check = CHECK_EVERY;
            loop {
                let updated = this.update(cx, |this, cx| {
                    if since_check >= CHECK_EVERY {
                        since_check = Duration::ZERO;
                        this.check_if_wanted(cx);
                    }
                    this.install_if_unnoticed(cx);
                });
                if updated.is_err() {
                    break;
                }
                cx.background_executor().timer(IDLE_CHECK).await;
                since_check += IDLE_CHECK;
            }
        });
        Self { model, state: State::Idle, work: None, _schedule: schedule }
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// The version that can be downloaded or installed now.
    pub fn offered(&self) -> Option<&Release> {
        match &self.state {
            State::Available(release) | State::Ready { release, .. } => Some(release),
            _ => None,
        }
    }

    fn mode(&self, cx: &App) -> Updates {
        self.model.read(cx).config().settings.updates
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.state, State::Checking | State::Downloading(_) | State::Installing)
    }

    fn check_if_wanted(&mut self, cx: &mut Context<Self>) {
        if self.mode(cx) != Updates::Off && !matches!(self.state, State::Ready { .. }) {
            self.check(false, cx);
        }
    }

    /// `asked` tells whether the user is waiting for the answer.
    pub fn check(&mut self, asked: bool, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.state = State::Checking;
        self.work = Some(cx.spawn(async move |this, cx| {
            let found = blocking(update::find).await;
            this.update(cx, |this, cx| {
                this.state = match found {
                    Ok(None) => State::UpToDate,
                    Ok(Some(release)) => State::Available(release),
                    Err(error) if asked => State::Failed { reason: describe(&error), release: None },
                    // Probably offline. The next attempt is tomorrow.
                    Err(_) => State::Idle,
                };
                cx.notify();
                if this.mode(cx) == Updates::Install {
                    this.download(cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// Downloads the release that was found, if there is one.
    pub fn download(&mut self, cx: &mut Context<Self>) {
        let State::Available(release) = &self.state else { return };
        let release = release.clone();
        let connections: Vec<Uuid> = self.model.read(cx).config().connections.iter().map(|c| c.id).collect();
        self.state = State::Downloading(release.clone());
        self.work = Some(cx.spawn(async move |this, cx| {
            let result = {
                let release = release.clone();
                blocking(move || {
                    let prepared = update::prepare(&release)?;
                    // Now rather than during the restart, as the keychain may ask.
                    Ok((prepared, update::passwords(connections)))
                })
                .await
            };
            this.update(cx, |this, cx| {
                this.state = match result {
                    Ok((prepared, passwords)) => State::Ready { release, prepared, passwords },
                    Err(error) => State::Failed { reason: describe(&error), release: Some(release) },
                };
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// With the window open, somebody may be in the middle of something.
    fn install_if_unnoticed(&mut self, cx: &mut Context<Self>) {
        if self.mode(cx) == Updates::Install && cx.windows().is_empty() {
            self.restart(cx);
        }
    }

    /// Replaces this version and opens the new one. Waits for running jobs.
    pub fn restart(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state, State::Ready { .. }) || !self.model.read(cx).is_idle() {
            return;
        }
        let State::Ready { release, prepared, passwords } = std::mem::replace(&mut self.state, State::Installing)
        else {
            return;
        };
        // Jobs that become due from here on run in the new version.
        self.model.update(cx, |model, _| model.pause());
        let arguments: &[&str] = if cx.windows().is_empty() { &[UPDATED, BACKGROUND] } else { &[UPDATED] };
        self.work = Some(cx.spawn(async move |this, cx| {
            let result = blocking(move || {
                let installed = prepared.install()?;
                // The new version works without them; it only has to ask.
                installed.hand_over(&passwords).ok();
                installed.open(arguments)?;
                // Kept until this process ends; the new version removes the rest.
                std::mem::forget(installed);
                Ok(())
            })
            .await;
            this.update(cx, |this, cx| match result {
                Ok(()) => cx.quit(),
                Err(error) => {
                    this.model.update(cx, |model, _| model.resume());
                    this.state = State::Failed { reason: describe(&error), release: Some(release) };
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }
}
