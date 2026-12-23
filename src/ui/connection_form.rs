use anyhow::{Context as _, Result, ensure};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme as _, Disableable as _, StyledExt as _,
        alert::Alert,
        button::{Button, ButtonVariants as _},
        form::{Field, Form},
        h_flex,
        input::{Input, InputState},
        select::Select,
        switch::Switch,
        v_flex,
    },
    prelude::FluentBuilder as _,
    *,
};
use uuid::Uuid;

use super::{
    model::Model,
    options::{Choices, choices, count, text_input, text_of},
};
use crate::{
    config::{Connection, SshTunnel, Tls, load_password, save_password},
    copy::describe,
    db::{self, Found},
    service,
};

pub enum FormEvent {
    Saved(Uuid),
    Closed,
    DeleteRequested(Uuid),
}

pub struct ConnectionForm {
    model: Entity<Model>,
    id: Uuid,
    is_new: bool,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    database: Entity<InputState>,
    tls: Entity<Choices<Tls>>,
    use_ssh: bool,
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_user: Entity<InputState>,
    ssh_identity: Entity<InputState>,
    writable: bool,
    status: Status,
    work: Option<Task<()>>,
    _database_changes: Subscription,
}

enum Status {
    Idle,
    Testing,
    Saving,
    Works(String),
    Problem(String),
}

impl EventEmitter<FormEvent> for ConnectionForm {}

impl ConnectionForm {
    pub fn new(
        model: Entity<Model>,
        existing: Option<Connection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let is_new = existing.is_none();
        let connection = existing.unwrap_or_else(|| Connection {
            id: Uuid::new_v4(),
            name: String::new(),
            host: "127.0.0.1".into(),
            port: 3306,
            user: "root".into(),
            database: String::new(),
            tls: Tls::Off,
            ssh: None,
            writable: false,
        });
        let use_ssh = connection.ssh.is_some();
        let ssh = connection.ssh.unwrap_or_default();
        let password_hint = if is_new { "" } else { "Unchanged" };
        let tls = [
            ("Off", Tls::Off),
            ("On, without checking the certificate", Tls::Unverified),
            ("On, checking the certificate", Tls::Verified),
        ];
        let database = text_input(connection.database, "All databases", window, cx);
        Self {
            // The switch below names what it applies to.
            _database_changes: cx.observe(&database, |_, _, cx| cx.notify()),
            model,
            id: connection.id,
            is_new,
            name: text_input(connection.name, "Shop, production", window, cx),
            host: text_input(connection.host, "127.0.0.1", window, cx),
            port: text_input(connection.port.to_string(), "3306", window, cx),
            user: text_input(connection.user, "", window, cx),
            password: cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(password_hint)),
            database,
            tls: choices(tls, Some(&connection.tls), window, cx),
            use_ssh,
            ssh_host: text_input(ssh.host, "bastion.example.com or an ~/.ssh/config alias", window, cx),
            ssh_port: text_input(ssh.port.map(|p| p.to_string()).unwrap_or_default(), "Default", window, cx),
            ssh_user: text_input(ssh.user.unwrap_or_default(), "Default", window, cx),
            ssh_identity: text_input(ssh.identity_file.unwrap_or_default(), "Default keys and SSH agent", window, cx),
            writable: connection.writable,
            status: Status::Idle,
            work: None,
        }
    }

    fn read(&self, cx: &App) -> Result<Connection> {
        let required = |input: &Entity<InputState>, name: &str| {
            let text = text_of(input, cx);
            ensure!(!text.is_empty(), "{name} is required.");
            Ok(text)
        };
        let optional = |input: &Entity<InputState>| Some(text_of(input, cx)).filter(|text| !text.is_empty());
        let port = |text: String, name: &str| {
            text.parse::<u16>().ok().filter(|port| *port > 0).with_context(|| format!("{name} must be a number from 1 to 65535."))
        };
        let ssh = if self.use_ssh {
            Some(SshTunnel {
                host: required(&self.ssh_host, "SSH host")?,
                port: optional(&self.ssh_port).map(|text| port(text, "SSH port")).transpose()?,
                user: optional(&self.ssh_user),
                identity_file: optional(&self.ssh_identity),
            })
        } else {
            None
        };
        Ok(Connection {
            id: self.id,
            name: required(&self.name, "Name")?,
            host: required(&self.host, "Host")?,
            port: port(text_of(&self.port, cx), "Port")?,
            user: required(&self.user, "User")?,
            database: text_of(&self.database, cx),
            tls: self.tls.read(cx).selected_value().copied().unwrap_or_default(),
            ssh,
            writable: self.writable,
        })
    }

    fn typed_password(&self, cx: &App) -> Option<String> {
        // Not trimmed: spaces can be part of a password.
        Some(self.password.read(cx).value().to_string()).filter(|password| !password.is_empty())
    }

    fn test(&mut self, cx: &mut Context<Self>) {
        let connection = match self.read(cx) {
            Ok(connection) => connection,
            Err(error) => return self.fail(error, cx),
        };
        let typed = self.typed_password(cx);
        let check = service::runtime().spawn(async move {
            let password = match typed {
                Some(password) => Some(password),
                None => tokio::task::spawn_blocking(move || load_password(connection.id)).await??,
            };
            db::check(&connection, password.as_deref()).await
        });
        self.status = Status::Testing;
        self.work = Some(cx.spawn(async move |this, cx| {
            let result = check.await.map_err(anyhow::Error::from).flatten();
            this.update(cx, |this, cx| {
                this.status = match result {
                    Ok(check) => {
                        let found = match check.found {
                            Found::Tables(tables) => count(tables.len(), "table"),
                            Found::Databases(databases) => match &databases[..] {
                                [] => "no database".into(),
                                names => format!("{}: {}", count(names.len(), "database"), names.join(", ")),
                            },
                        };
                        Status::Works(format!("Connected to MySQL {}. Found {found}.", check.version))
                    }
                    Err(error) => Status::Problem(describe(&error)),
                };
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let connection = match self.read(cx) {
            Ok(connection) => connection,
            Err(error) => return self.fail(error, cx),
        };
        let password = self.typed_password(cx);
        self.status = Status::Saving;
        self.work = Some(cx.spawn(async move |this, cx| {
            let id = connection.id;
            // Off the main thread, as the keychain may ask for permission.
            let stored = match password {
                Some(password) => {
                    cx.background_executor().spawn(async move { save_password(id, &password) }).await
                }
                None => Ok(()),
            };
            this.update(cx, |this, cx| {
                let saved = stored
                    .and_then(|()| this.model.update(cx, |model, cx| model.save_connection(connection, cx)));
                match saved {
                    Ok(()) => cx.emit(FormEvent::Saved(id)),
                    Err(error) => this.fail(error, cx),
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn fail(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        self.status = Status::Problem(describe(&error));
        cx.notify();
    }
}

impl Render for ConnectionForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = matches!(self.status, Status::Testing | Status::Saving);
        let field = |label: &'static str, input: &Entity<InputState>| {
            Field::new().label(label).child(Input::new(input).aria_label(label))
        };
        let section = |title: &'static str| div().font_semibold().child(title);

        let server = Form::new()
            .columns(2)
            .child(field("Name", &self.name).col_span(2))
            .child(field("Host", &self.host).when(self.use_ssh, |field| {
                field.description("As seen from the SSH server")
            }))
            .child(field("Port", &self.port))
            .child(field("User", &self.user))
            .child(Field::new().label("Password").child(
                Input::new(&self.password).aria_label("Password").mask_toggle(),
            ).description("Kept in the system keychain"))
            .child(field("Database", &self.database).description("Leave empty to choose one in each job"))
            .child(Field::new().label("Encryption (TLS)").child(
                Select::new(&self.tls).accessibility_label("Encryption (TLS)"),
            ));

        let ssh = v_flex()
            .gap_3()
            .child(
                Switch::new("use-ssh")
                    .label("Connect through an SSH tunnel")
                    .checked(self.use_ssh)
                    .on_change(cx.listener(|this, value, _, cx| {
                        this.use_ssh = *value;
                        cx.notify();
                    })),
            )
            .when(self.use_ssh, |this| {
                this.child(
                    Form::new()
                        .columns(2)
                        .child(field("SSH host", &self.ssh_host))
                        .child(field("SSH port", &self.ssh_port))
                        .child(field("SSH user", &self.ssh_user))
                        .child(field("Private key file", &self.ssh_identity)),
                )
            });

        let all_databases = text_of(&self.database, cx).is_empty();
        let access = v_flex()
            .gap_1()
            .child(
                Switch::new("writable")
                    .label(if all_databases {
                        "Allow jobs to replace tables in all databases of this connection"
                    } else {
                        "Allow jobs to replace tables in this database"
                    })
                    .checked(self.writable)
                    .on_change(cx.listener(|this, value, _, cx| {
                        this.writable = *value;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("Turn this on for development databases only. When it is off, jobs can only read from here."),
            );

        let status = match &self.status {
            Status::Works(message) => Some(Alert::success("status", message.clone())),
            Status::Problem(message) => Some(Alert::error("status", message.clone())),
            _ => None,
        };

        let actions = h_flex()
            .gap_2()
            .when(!self.is_new, |this| {
                this.child(Button::new("delete").label("Delete…").ghost().icon(IconName::Trash).disabled(busy).on_click(
                    cx.listener(|this, _, _, cx| cx.emit(FormEvent::DeleteRequested(this.id))),
                ))
            })
            .child(div().flex_1())
            .child(
                Button::new("test")
                    .label("Test connection")
                    .loading(matches!(self.status, Status::Testing))
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.test(cx))),
            )
            .child(
                Button::new("close")
                    .label("Cancel")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Closed))),
            )
            .child(
                Button::new("save")
                    .label("Save")
                    .primary()
                    .loading(matches!(self.status, Status::Saving))
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            );

        v_flex()
            .size_full()
            .child(
                v_flex().id("connection-form").flex_1().min_h_0().overflow_y_scroll().p_6().gap_6()
                    .child(div().text_xl().font_semibold().child(if self.is_new { "New connection" } else { "Edit connection" }))
                    .child(server)
                    .child(v_flex().gap_3().child(section("SSH")).child(ssh))
                    .child(v_flex().gap_3().child(section("Access")).child(access)),
            )
            .child(
                v_flex().px_6().py_4().gap_3().border_t_1().border_color(cx.theme().border)
                    .children(status)
                    .child(actions),
            )
    }
}
