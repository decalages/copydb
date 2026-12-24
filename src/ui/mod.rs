//! The desktop app.

mod about;
mod connection_form;
mod job_form;
mod job_page;
mod model;
mod options;
mod root;
mod settings_page;
mod transfer_page;
mod tray;
mod updater;

use std::{borrow::Cow, time::Duration};

use gpui_kit::{component::Theme, *};

use tokio::sync::mpsc;

use crate::{
    autostart,
    config::{Settings, Store},
    copy::describe,
    instance,
    program::{BACKGROUND, CONFIG_FOLDER, UPDATED},
    service, update,
};
use model::{Model, ModelEvent};
use root::RootView;
use tray::Tray;
use updater::Updater;

gpui_kit::assets::icon_assets!(ExtraIcons, [ArrowLeftRight, Circle, Copy, Database, Pencil, Play, Settings, Trash]);

/// The components' own icons plus the ones only this app uses.
struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        Ok(paths)
    }
}

actions!(copydb, [About, OpenSettings, Quit, CloseWindow]);

/// Desktops can take a while to show icons after the user logs in.
const TRAY_RETRY: Duration = Duration::from_secs(3);
const TRAY_ATTEMPTS: usize = 10;
/// How long the version that was replaced may take to quit.
const HANDOVER: Duration = Duration::from_secs(30);

/// The arguments are the ones defined in [`crate::program`].
pub fn run(arguments: &[&str]) -> anyhow::Result<()> {
    let background = arguments.contains(&BACKGROUND);
    let updated = arguments.contains(&UPDATED);

    let store = Store::open_default()?;
    let patience = if updated { HANDOVER } else { Duration::ZERO };
    let Some(mut instance) = instance::claim(store.folder(), patience)? else {
        return if background { Ok(()) } else { instance::show_running(store.folder()) };
    };
    let listener = instance.listener.take();
    let config = store.load_config()?;
    let history = store.load_history()?;
    // With another folder this is a copy for testing.
    if std::env::var_os(CONFIG_FOLDER).is_none() {
        autostart::refresh().ok();
    }
    update::clean_up();

    let app = gpui_kit::application().with_assets(AppAssets).with_quit_mode(QuitMode::Explicit);
    // The model outlives the window, so scheduled jobs keep running after the
    // window is closed. Clicking the Dock icon opens it again.
    app.on_reopen(show_window);
    app.run(move |cx| {
        gpui_kit::init(cx);
        let model = cx.new(|cx| Model::new(store, config, history, cx));
        let updater = cx.new(|cx| Updater::new(model.clone(), cx));
        let (commands, mut received) = mpsc::unbounded_channel();
        if let Some(listener) = listener {
            listen(listener, commands.clone());
        }
        cx.set_global(Shared {
            model: model.clone(),
            updater,
            commands,
            tray: None,
            tray_problem: None,
            tray_work: None,
        });
        cx.spawn(async move |cx| {
            while let Some(command) = received.recv().await {
                cx.update(|cx| match command {
                    tray::Command::Show => show_window(cx),
                    tray::Command::Quit => quit(cx),
                });
            }
        })
        .detach();

        cx.on_action(|_: &Quit, cx| quit(cx));
        // Here rather than in the window, where it depends on what has the focus.
        cx.on_action(|_: &CloseWindow, cx| {
            if !stays_without_window(cx) {
                return quit(cx);
            }
            cx.defer(|cx| {
                if let Some(window) = front_window(cx) {
                    window.update(cx, |_, window, _| window.remove_window()).ok();
                }
            });
        });
        cx.on_action(|_: &About, cx| {
            // Later, because the window that sent this is still busy with it.
            cx.defer(|cx| {
                // The menu stays available when the window is closed.
                if cx.windows().is_empty() {
                    open_window(cx);
                }
                if let Some(window) = front_window(cx) {
                    window.update(cx, |_, window, cx| about::open(window, cx)).ok();
                }
            });
        });
        cx.on_action(|_: &OpenSettings, cx| {
            cx.defer(|cx| {
                if cx.windows().is_empty() {
                    open_window(cx);
                }
                // The window shows its own pages, so it is asked through the model.
                cx.global::<Shared>().model.clone().update(cx, |_, cx| cx.emit(ModelEvent::SettingsRequested));
            });
        });
        let is_macos = cfg!(target_os = "macos");
        let (quit_key, close_key, settings_key) =
            if is_macos { ("cmd-q", "cmd-w", "cmd-,") } else { ("ctrl-q", "ctrl-w", "ctrl-,") };
        cx.bind_keys([
            KeyBinding::new(quit_key, Quit, None),
            KeyBinding::new(close_key, CloseWindow, None),
            KeyBinding::new(settings_key, OpenSettings, None),
        ]);
        cx.set_menus([
            Menu::new("Copydb").items([
                MenuItem::action("About Copydb", About),
                MenuItem::separator(),
                MenuItem::action("Settings…", OpenSettings),
                MenuItem::separator(),
                MenuItem::action("Quit Copydb", Quit),
            ]),
            Menu::new("Window").items([MenuItem::action("Close Window", CloseWindow)]),
        ]);
        cx.on_app_quit(move |cx| {
            // Held until here, so that no second copy starts any earlier.
            let _instance = &instance;
            model.update(cx, |model, _| model.cancel_all());
            async {}
        })
        .detach();

        let has_tray = model_settings(cx).tray;
        apply_tray(cx);
        // Without an icon there would be no way to open the window.
        if !background || !(is_macos || has_tray) {
            open_window(cx);
            cx.activate(true);
        }
    });
    Ok(())
}

struct Shared {
    model: Entity<Model>,
    updater: Entity<Updater>,
    commands: tray::Commands,
    tray: Option<Tray>,
    tray_problem: Option<String>,
    tray_work: Option<Task<()>>,
}

impl Global for Shared {}

fn model_settings(cx: &App) -> &Settings {
    &cx.global::<Shared>().model.read(cx).config().settings
}

/// Why the icon that the user wants is not shown.
fn tray_problem(cx: &App) -> Option<&str> {
    cx.global::<Shared>().tray_problem.as_deref()
}

/// Whether the app can be reached again once its window is closed.
fn stays_without_window(cx: &App) -> bool {
    cfg!(target_os = "macos") || cx.global::<Shared>().tray.is_some()
}

/// Shows or removes the icon, as the settings say.
fn apply_tray(cx: &mut App) {
    let wanted = model_settings(cx).tray;
    let shared = cx.global_mut::<Shared>();
    shared.tray_problem = None;
    shared.tray_work = None;
    if !wanted {
        shared.tray = None;
        return;
    }
    if shared.tray.is_some() {
        return;
    }
    let commands = shared.commands.clone();
    let work = cx.spawn(async move |cx| {
        for attempt in 1.. {
            let created = tray::create(commands.clone()).await;
            let retry = cx.update(|cx| match created {
                Ok(tray) => {
                    let shared = cx.global_mut::<Shared>();
                    (shared.tray, shared.tray_problem) = (Some(tray), None);
                    cx.refresh_windows();
                    false
                }
                Err(error) => {
                    cx.global_mut::<Shared>().tray_problem = Some(describe(&error));
                    cx.refresh_windows();
                    let retry = attempt < TRAY_ATTEMPTS;
                    if !retry && cx.windows().is_empty() && !stays_without_window(cx) {
                        open_window(cx);
                    }
                    retry
                }
            });
            if !retry {
                break;
            }
            cx.background_executor().timer(TRAY_RETRY).await;
        }
    });
    cx.global_mut::<Shared>().tray_work = Some(work);
}

/// Another copy of the app connects when the user opens it again.
fn listen(listener: std::net::TcpListener, commands: tray::Commands) {
    service::runtime().spawn(async move {
        listener.set_nonblocking(true)?;
        let listener = tokio::net::TcpListener::from_std(listener)?;
        loop {
            listener.accept().await?;
            if commands.send(tray::Command::Show).is_err() {
                return std::io::Result::Ok(());
            }
        }
    });
}

fn show_window(cx: &mut App) {
    match front_window(cx) {
        Some(window) => {
            window.update(cx, |_, window, _| window.activate_window()).ok();
        }
        None => open_window(cx),
    }
    cx.activate(true);
}

fn front_window(cx: &App) -> Option<AnyWindowHandle> {
    cx.active_window().or_else(|| cx.windows().first().copied())
}

/// Quits once a running copy has been cancelled and has cleaned up.
fn quit(cx: &mut App) {
    let model = cx.global::<Shared>().model.clone();
    model.update(cx, |model, cx| model.quit(cx));
}

fn open_window(cx: &mut App) {
    let shared = cx.global::<Shared>();
    let (model, updater) = (shared.model.clone(), shared.updater.clone());
    let options = WindowOptions {
        titlebar: Some(TitlebarOptions { title: Some("Copydb".into()), ..Default::default() }),
        window_bounds: Some(WindowBounds::centered(None, size(px(1040.), px(720.)), cx)),
        window_min_size: Some(size(px(820.), px(520.))),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, |window, cx| {
        Theme::sync_system_appearance(Some(window), cx);
        window
            .observe_window_appearance(|window, cx| Theme::sync_system_appearance(Some(window), cx))
            .detach();
        // Without a way to open it again, closing the window quits, but only
        // after a running copy has cleaned up.
        window.on_window_should_close(cx, |_, cx| {
            let stays = stays_without_window(cx);
            if !stays {
                quit(cx);
            }
            stays
        });
        cx.new(|cx| RootView::new(model, updater, window, cx))
    })
    .detach_and_log_err(cx);
}
