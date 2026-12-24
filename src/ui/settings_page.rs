//! How the app starts, shows itself and stays up to date.

use gpui_kit::{
    component::{
        ActiveTheme as _, Disableable as _, StyledExt as _,
        alert::Alert,
        button::{Button, ButtonVariants as _},
        h_flex,
        select::Select,
        switch::Switch,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};

use super::{
    apply_tray,
    model::Model,
    options::{Choices, choices},
    tray_problem,
    updater::{State, Updater},
};
use crate::{autostart, config::{Settings, Updates}, copy::describe, update};

pub struct SettingsPage {
    model: Entity<Model>,
    updater: Entity<Updater>,
    autostart: bool,
    updates: Entity<Choices<Updates>>,
    problem: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsPage {
    pub fn new(
        model: Entity<Model>,
        updater: Entity<Updater>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let updates = [
            ("Do not look for updates", Updates::Off),
            ("Tell me about updates", Updates::Notify),
            ("Install updates automatically", Updates::Install),
        ];
        let chosen = model.read(cx).config().settings.updates;
        let updates = choices(updates, Some(&chosen), window, cx);
        let subscriptions = vec![
            cx.observe(&model, |_, _, cx| cx.notify()),
            cx.observe(&updater, |_, _, cx| cx.notify()),
            cx.observe(&updates, |this, updates, cx| {
                let Some(chosen) = updates.read(cx).selected_value().copied() else { return };
                if this.model.read(cx).config().settings.updates != chosen {
                    this.change(|settings| settings.updates = chosen, cx);
                    if chosen == Updates::Install {
                        this.updater.update(cx, |updater, cx| updater.download(cx));
                    }
                }
            }),
        ];
        Self {
            model,
            updater,
            autostart: autostart::is_enabled(),
            updates,
            problem: None,
            _subscriptions: subscriptions,
        }
    }

    fn change(&mut self, edit: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
        let mut settings = self.model.read(cx).config().settings.clone();
        edit(&mut settings);
        let saved = self.model.update(cx, |model, cx| model.save_settings(settings, cx));
        self.problem = saved.err().map(|error| describe(&error));
        cx.notify();
    }

    fn set_autostart(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let result = if enabled { autostart::enable() } else { autostart::disable() };
        self.problem = result.err().map(|error| describe(&error));
        self.autostart = autostart::is_enabled();
        cx.notify();
    }

    fn render_updates(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let updater = self.updater.read(cx);
        let idle = self.model.read(cx).is_idle();
        let act = |id: &'static str, label: &'static str, act: fn(&mut Updater, &mut Context<Updater>)| {
            let updater = self.updater.clone();
            Button::new(id).label(label).on_click(move |_, _, cx| updater.update(cx, act))
        };
        let check = || act("check", "Check now", |updater, cx| updater.check(true, cx));
        let page = |url: &str| {
            let url = url.to_string();
            Button::new("release-page").label("Open the download page").on_click(move |_, _, cx| cx.open_url(&url))
        };
        let status = |text: String, buttons: Vec<Button>| {
            h_flex().gap_3().child(div().text_sm().child(text)).children(buttons).into_any_element()
        };
        let state = match updater.state() {
            State::Idle => status(format!("This is version {}.", update::VERSION), vec![check()]),
            State::Checking => status("Looking for a newer version…".into(), vec![check().disabled(true)]),
            State::UpToDate => {
                status(format!("Version {} is the latest version.", update::VERSION), vec![check()])
            }
            State::Available(release) => status(
                format!("Version {} is available. This is version {}.", release.version, update::VERSION),
                vec![act("download", "Download", |updater, cx| updater.download(cx)).primary(), page(&release.page)],
            ),
            State::Downloading(release) => status(format!("Downloading version {}…", release.version), vec![]),
            State::Ready { release, .. } => status(
                if idle {
                    format!("Version {} is ready.", release.version)
                } else {
                    format!("Version {} is ready. Wait for the running job to finish.", release.version)
                },
                vec![
                    act("restart", "Restart and update", |updater, cx| updater.restart(cx))
                        .primary()
                        .disabled(!idle),
                ],
            ),
            State::Installing => status("Installing the new version…".into(), vec![]),
            State::Failed { reason, release } => v_flex()
                .gap_3()
                .child(Alert::error("update-problem", reason.clone()))
                .child(h_flex().gap_3().child(check()).children(release.as_ref().map(|r| page(&r.page))))
                .into_any_element(),
        };
        v_flex()
            .gap_3()
            .child(div().w(px(320.)).child(Select::new(&self.updates).accessibility_label("Updates")))
            .child(state)
    }
}

impl Render for SettingsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let hint = |text: SharedString| div().text_sm().text_color(muted).child(text);
        let section = |title: &'static str| div().font_semibold().child(title);
        let is_macos = cfg!(target_os = "macos");

        let start = v_flex()
            .gap_1()
            .child(
                Switch::new("autostart")
                    .label("Start Copydb when I log in")
                    .checked(self.autostart)
                    .on_change(cx.listener(|this, value, _, cx| this.set_autostart(*value, cx))),
            )
            .child(hint("It starts without opening its window, and runs scheduled jobs.".into()));

        let tray = v_flex()
            .gap_1()
            .child(
                Switch::new("tray")
                    .label(if is_macos { "Show Copydb in the menu bar" } else { "Show Copydb in the notification area" })
                    .checked(self.model.read(cx).config().settings.tray)
                    .on_change(cx.listener(|this, value, _, cx| {
                        let value = *value;
                        this.change(|settings| settings.tray = value, cx);
                        apply_tray(cx);
                    })),
            )
            .when(!is_macos, |this| {
                this.child(hint(
                    "Closing the window then keeps Copydb running. Quit it from the menu of the icon.".into(),
                ))
            })
            .children(tray_problem(cx).map(|problem| hint(format!("Not shown: {problem}.").into())));

        v_flex()
            .id("settings")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .gap_6()
            .child(div().text_xl().font_semibold().child("Settings"))
            .children(self.problem.clone().map(|problem| Alert::error("settings-problem", problem)))
            .child(v_flex().gap_4().child(section("Running in the background")).child(start).child(tray))
            .child(v_flex().gap_3().child(section("Updates")).child(self.render_updates(cx)))
    }
}
