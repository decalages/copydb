//! The desktop app.

mod about;
mod connection_form;
mod job_form;
mod job_page;
mod model;
mod options;
mod root;
mod transfer_page;

use std::borrow::Cow;

use gpui_kit::{component::Theme, *};

use crate::config::Store;
use model::Model;
use root::RootView;

gpui_kit::assets::icon_assets!(ExtraIcons, [ArrowLeftRight, Circle, Copy, Database, Pencil, Play, Trash]);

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

actions!(copydb, [About, Quit, CloseWindow]);

pub fn run() -> anyhow::Result<()> {
    let store = Store::open_default()?;
    let config = store.load_config()?;
    let history = store.load_history()?;

    let app = gpui_kit::application().with_assets(AppAssets);
    // The model outlives the window, so scheduled jobs keep running after the
    // window is closed. Clicking the Dock icon opens it again.
    app.on_reopen(|cx| {
        if cx.windows().is_empty() {
            open_window(cx);
        }
        cx.activate(true);
    });
    app.run(move |cx| {
        gpui_kit::init(cx);
        let model = cx.new(|cx| Model::new(store, config, history, cx));
        cx.set_global(SharedModel(model.clone()));

        cx.on_action(|_: &Quit, cx| quit(cx));
        // Here rather than in the window, where it depends on what has the focus.
        cx.on_action(|_: &CloseWindow, cx| {
            if !cfg!(target_os = "macos") {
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
        let (quit_key, close_key) =
            if cfg!(target_os = "macos") { ("cmd-q", "cmd-w") } else { ("ctrl-q", "ctrl-w") };
        cx.bind_keys([
            KeyBinding::new(quit_key, Quit, None),
            KeyBinding::new(close_key, CloseWindow, None),
        ]);
        cx.set_menus([
            Menu::new("Copydb").items([
                MenuItem::action("About Copydb", About),
                MenuItem::separator(),
                MenuItem::action("Quit Copydb", Quit),
            ]),
            Menu::new("Window").items([MenuItem::action("Close Window", CloseWindow)]),
        ]);
        cx.on_app_quit(move |cx| {
            model.update(cx, |model, _| model.cancel_all());
            async {}
        })
        .detach();

        open_window(cx);
        cx.activate(true);
    });
    Ok(())
}

struct SharedModel(Entity<Model>);

impl Global for SharedModel {}

fn front_window(cx: &App) -> Option<AnyWindowHandle> {
    cx.active_window().or_else(|| cx.windows().first().copied())
}

/// Quits once a running copy has been cancelled and has cleaned up.
fn quit(cx: &mut App) {
    let model = cx.global::<SharedModel>().0.clone();
    model.update(cx, |model, cx| model.quit(cx));
}

fn open_window(cx: &mut App) {
    let model = cx.global::<SharedModel>().0.clone();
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
        if !cfg!(target_os = "macos") {
            // Without a Dock icon to reopen it, closing the window quits, but
            // only after a running copy has cleaned up.
            window.on_window_should_close(cx, |_, cx| {
                quit(cx);
                false
            });
        }
        cx.new(|cx| RootView::new(model, window, cx))
    })
    .detach_and_log_err(cx);
}
