//! The window: a list of jobs and connections beside the selected one.

use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, StyledExt as _, WindowExt as _,
        button::{Button, ButtonVariant, ButtonVariants as _},
        notification::Notification,
        sidebar::{Sidebar, SidebarCollapsible, SidebarGroup, SidebarMenu, SidebarMenuItem},
        spinner::Spinner,
        v_flex, h_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use uuid::Uuid;

use super::{
    About,
    connection_form::{ConnectionForm, FormEvent},
    job_form::JobForm,
    job_page::{self, describe_tables},
    model::{Model, ModelEvent},
    settings_page::SettingsPage,
    transfer_page::{TransferEvent, TransferPage},
    updater::Updater,
};
use crate::config::{Destination, Outcome, Trigger};

enum Page {
    Welcome,
    Job(Uuid),
    JobForm { id: Option<Uuid>, form: Entity<JobForm>, _events: Subscription },
    ConnectionForm { id: Option<Uuid>, form: Entity<ConnectionForm>, _events: Subscription },
    Transfer { page: Entity<TransferPage>, _events: Subscription },
    Settings(Entity<SettingsPage>),
}

pub struct RootView {
    model: Entity<Model>,
    updater: Entity<Updater>,
    page: Page,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl RootView {
    pub fn new(
        model: Entity<Model>,
        updater: Entity<Updater>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![
            cx.observe(&model, |_, _, cx| cx.notify()),
            cx.observe(&updater, |_, _, cx| cx.notify()),
            cx.subscribe_in(&model, window, |this, _, event, window, cx| {
                this.report(event, window, cx);
            }),
        ];
        let page = match model.read(cx).config().jobs.first() {
            Some(job) => Page::Job(job.id),
            None => Page::Welcome,
        };
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self { model, updater, page, focus, _subscriptions: subscriptions }
    }

    fn report(&mut self, event: &ModelEvent, window: &mut Window, cx: &mut Context<Self>) {
        let notification = match event {
            ModelEvent::SettingsRequested => return self.show_settings(window, cx),
            ModelEvent::Problem(problem) => Notification::error(problem.clone()),
            ModelEvent::Finished(record) => {
                let name = match self.model.read(cx).config().job(record.job) {
                    Some(job) => job.name.clone(),
                    None => return,
                };
                match &record.outcome {
                    Outcome::Succeeded if record.warnings.is_empty() => {
                        Notification::success(format!("{name} finished"))
                    }
                    Outcome::Succeeded => Notification::warning(format!("{name} finished with warnings")),
                    Outcome::Failed(_) => Notification::error(format!("{name} failed")),
                    Outcome::Cancelled => return,
                }
            }
        };
        window.push_notification(notification, cx);
    }

    fn show_job(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.page = Page::Job(id);
        cx.notify();
    }

    fn show_default(&mut self, cx: &mut Context<Self>) {
        self.page = match self.model.read(cx).config().jobs.first() {
            Some(job) => Page::Job(job.id),
            None => Page::Welcome,
        };
        cx.notify();
    }

    pub fn edit_job(&mut self, id: Option<Uuid>, window: &mut Window, cx: &mut Context<Self>) {
        let job = id.and_then(|id| self.model.read(cx).config().job(id).cloned());
        let form = cx.new(|cx| JobForm::new(self.model.clone(), job, window, cx));
        let events = cx.subscribe_in(&form, window, move |this, _, event, window, cx| match event {
            FormEvent::Saved(id) => this.show_job(*id, cx),
            FormEvent::Closed => match id {
                Some(id) => this.show_job(id, cx),
                None => this.show_default(cx),
            },
            FormEvent::DeleteRequested(id) => this.confirm_delete_job(*id, window, cx),
        });
        self.page = Page::JobForm { id, form, _events: events };
        cx.notify();
    }

    fn edit_connection(&mut self, id: Option<Uuid>, window: &mut Window, cx: &mut Context<Self>) {
        let connection = id.and_then(|id| self.model.read(cx).config().connection(id).cloned());
        let form = cx.new(|cx| ConnectionForm::new(self.model.clone(), connection, window, cx));
        let events = cx.subscribe_in(&form, window, |this, _, event, window, cx| match event {
            FormEvent::Saved(_) => {
                window.push_notification(Notification::success("Connection saved"), cx);
                this.show_default(cx);
            }
            FormEvent::Closed => this.show_default(cx),
            FormEvent::DeleteRequested(id) => this.confirm_delete_connection(*id, window, cx),
        });
        self.page = Page::ConnectionForm { id, form, _events: events };
        cx.notify();
    }

    fn show_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = cx.new(|cx| SettingsPage::new(self.model.clone(), self.updater.clone(), window, cx));
        self.page = Page::Settings(page);
        cx.notify();
    }

    fn show_transfer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = cx.new(|_| TransferPage::new(self.model.clone()));
        let events = cx.subscribe_in(&page, window, |this, _, event, window, cx| {
            let message = match event {
                TransferEvent::Imported(summary) => {
                    this.show_default(cx);
                    summary.clone()
                }
                TransferEvent::Exported(path) => format!("Exported to {}", path.display()),
            };
            window.push_notification(Notification::success(message), cx);
        });
        self.page = Page::Transfer { page, _events: events };
        cx.notify();
    }

    pub fn cancel_job(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.model.update(cx, |model, cx| model.cancel(id, cx));
    }

    pub fn confirm_run(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let config = self.model.read(cx).config();
        let Some(job) = config.job(id) else { return };
        let destination = match &job.destination {
            Destination::Connection(id) => config.connection(*id),
            // A backup is a new file, so there is nothing to warn about.
            Destination::Folder(_) => {
                return self.model.update(cx, |model, cx| model.start(id, Trigger::Manual, cx));
            }
        };
        let Some(destination) = destination else { return };
        // Without a database the run itself explains what is missing.
        let destination =
            destination.with_database(job.destination_database.as_deref()).unwrap_or_else(|_| destination.clone());
        let description = format!(
            "This copies {} and replaces them in {} ({}). Changes made there are lost.",
            describe_tables(job),
            destination.name,
            destination.address()
        );
        self.confirm(
            "Replace the tables now?",
            description,
            ("Replace tables", ButtonVariant::Primary),
            move |this, _, cx| this.model.update(cx, |model, cx| model.start(id, Trigger::Manual, cx)),
            window,
            cx,
        );
    }

    fn confirm_delete_job(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm(
            "Delete this job?",
            "Its schedule stops. No database is changed.".into(),
            ("Delete job", ButtonVariant::Danger),
            move |this, window, cx| {
                let result = this.model.update(cx, |model, cx| model.delete_job(id, cx));
                this.finish_delete(result, window, cx);
            },
            window,
            cx,
        );
    }

    fn confirm_delete_connection(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm(
            "Delete this connection?",
            "Its saved password is removed too. The database itself is not changed.".into(),
            ("Delete connection", ButtonVariant::Danger),
            move |this, window, cx| {
                let result = this.model.update(cx, |model, cx| model.delete_connection(id, cx));
                if result.is_ok() {
                    cx.background_executor()
                        .spawn(async move { crate::config::save_password(id, "").ok() })
                        .detach();
                }
                this.finish_delete(result, window, cx);
            },
            window,
            cx,
        );
    }

    fn finish_delete(&mut self, result: anyhow::Result<()>, window: &mut Window, cx: &mut Context<Self>) {
        match result {
            Ok(()) => self.show_default(cx),
            Err(error) => window.push_notification(Notification::error(format!("{error:#}")), cx),
        }
    }

    fn confirm(
        &mut self,
        title: &'static str,
        description: String,
        (action, variant): (&'static str, ButtonVariant),
        on_confirm: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Clone + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (this, on_confirm) = (this.clone(), on_confirm.clone());
            alert
                .title(title)
                .description(description.clone())
                .ok_text(action)
                .ok_variant(variant)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    this.update(cx, |this, cx| on_confirm(this, window, cx)).ok();
                    true
                })
        });
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.read(cx);
        let jobs = model.config().jobs.iter().map(|job| {
            let id = job.id;
            let active = match &self.page {
                Page::Job(shown) => *shown == id,
                Page::JobForm { id: shown, .. } => *shown == Some(id),
                _ => false,
            };
            let running = model.running(id).is_some();
            SidebarMenuItem::new(job.name.clone())
                .id(SharedString::from(format!("job-{id}")))
                .icon(IconName::Copy)
                .active(active)
                .when(running, |item| item.suffix(|_, _| Spinner::new()))
                .on_click(cx.listener(move |this, _, _, cx| this.show_job(id, cx)))
        });
        let new_job = SidebarMenuItem::new("New job")
            .id("new-job")
            .icon(IconName::Plus)
            .active(matches!(self.page, Page::JobForm { id: None, .. }))
            .on_click(cx.listener(|this, _, window, cx| this.edit_job(None, window, cx)));

        let connections = model.config().connections.iter().map(|connection| {
            let id = connection.id;
            let active = matches!(&self.page, Page::ConnectionForm { id: shown, .. } if *shown == Some(id));
            SidebarMenuItem::new(connection.name.clone())
                .id(SharedString::from(format!("connection-{id}")))
                .icon(IconName::Database)
                .active(active)
                .on_click(cx.listener(move |this, _, window, cx| this.edit_connection(Some(id), window, cx)))
        });
        let new_connection = SidebarMenuItem::new("New connection")
            .id("new-connection")
            .icon(IconName::Plus)
            .active(matches!(self.page, Page::ConnectionForm { id: None, .. }))
            .on_click(cx.listener(|this, _, window, cx| this.edit_connection(None, window, cx)));

        let transfer = SidebarMenuItem::new("Import and export")
            .id("transfer")
            .icon(IconName::ArrowLeftRight)
            .active(matches!(self.page, Page::Transfer { .. }))
            .on_click(cx.listener(|this, _, window, cx| this.show_transfer(window, cx)));

        let settings = SidebarMenuItem::new("Settings")
            .id("settings")
            .icon(IconName::Settings)
            .active(matches!(self.page, Page::Settings(_)))
            .on_click(cx.listener(|this, _, window, cx| this.show_settings(window, cx)));
        let update = self.updater.read(cx).offered().map(|release| {
            Button::new("update")
                .label(format!("Update to {}", release.version))
                .on_click(cx.listener(|this, _, window, cx| this.show_settings(window, cx)))
        });

        Sidebar::new("navigation")
            .collapsible(SidebarCollapsible::None)
            .w(px(240.))
            .child(SidebarGroup::new("Jobs").child(SidebarMenu::new().children(jobs).child(new_job)))
            .child(
                SidebarGroup::new("Connections")
                    .child(SidebarMenu::new().children(connections).child(new_connection).child(transfer)),
            )
            .child(SidebarGroup::new("Copydb").child(SidebarMenu::new().child(settings)))
            // Only macOS shows the menu bar.
            .when(update.is_some() || !cfg!(target_os = "macos"), |sidebar| {
                let about = (!cfg!(target_os = "macos")).then(|| {
                    Button::new("about")
                        .label("About Copydb")
                        .ghost()
                        .on_click(|_, window, cx| window.dispatch_action(Box::new(About), cx))
                });
                sidebar.footer(v_flex().w_full().gap_2().children(update).children(about))
            })
    }

    fn render_welcome(&self, cx: &mut Context<Self>) -> AnyElement {
        let connections = self.model.read(cx).config().connections.len();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .p_6()
            .child(div().text_xl().font_semibold().child("Copy tables between MySQL databases"))
            .child(
                div().max_w(px(440.)).text_center().text_color(cx.theme().muted_foreground).child(
                    if connections < 2 {
                        "Add the database to copy from and the one to copy into. Then create a job to choose the tables."
                    } else {
                        "Create a job to choose the tables and when to copy them."
                    },
                ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("add-connection")
                            .label("Add connection")
                            .when(connections < 2, |button| button.primary())
                            .on_click(cx.listener(|this, _, window, cx| this.edit_connection(None, window, cx))),
                    )
                    .when(connections < 2, |this| {
                        this.child(
                            Button::new("import-connections")
                                .label("Import connections")
                                .on_click(cx.listener(|this, _, window, cx| this.show_transfer(window, cx))),
                        )
                    })
                    .when(connections >= 2, |this| {
                        this.child(
                            Button::new("add-job")
                                .label("Create job")
                                .primary()
                                .on_click(cx.listener(|this, _, window, cx| this.edit_job(None, window, cx))),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl Render for RootView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match &self.page {
            Page::Welcome => self.render_welcome(cx),
            Page::Job(id) => {
                let model = self.model.read(cx);
                match model.config().job(*id) {
                    Some(job) => job_page::render(job, model, cx),
                    None => self.render_welcome(cx),
                }
            }
            Page::JobForm { form, .. } => form.clone().into_any_element(),
            Page::ConnectionForm { form, .. } => form.clone().into_any_element(),
            Page::Transfer { page, .. } => page.clone().into_any_element(),
            Page::Settings(page) => page.clone().into_any_element(),
        };
        h_flex()
            .track_focus(&self.focus)
            .size_full()
            .items_stretch()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_sidebar(cx))
            .child(div().flex_1().min_w_0().h_full().child(page))
    }
}
