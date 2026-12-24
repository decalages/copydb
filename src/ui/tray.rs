//! The icon in the macOS menu bar, or the notification area elsewhere.

use anyhow::Result;
use tokio::sync::mpsc::UnboundedSender;

/// What the icon and other running copies of the app can ask for.
#[derive(Clone, Copy, Debug)]
pub enum Command {
    Show,
    Quit,
}

pub type Commands = UnboundedSender<Command>;

const OPEN: &str = "Open Copydb";
const QUIT: &str = "Quit Copydb";

fn icon_rgba(png: &[u8]) -> Result<image::RgbaImage> {
    Ok(image::load_from_memory_with_format(png, image::ImageFormat::Png)?.into_rgba8())
}

/// Removes the icon when dropped.
#[cfg(not(target_os = "linux"))]
pub struct Tray {
    _icon: tray_icon::TrayIcon,
}

/// Must run on the main thread, while the app is running.
#[cfg(not(target_os = "linux"))]
pub async fn create(commands: Commands) -> Result<Tray> {
    use std::sync::Arc;

    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    };

    let is_macos = cfg!(target_os = "macos");
    let png: &[u8] = if is_macos {
        include_bytes!("../../icon/tray.png")
    } else {
        include_bytes!("../../icon/tray-color.png")
    };
    let image = icon_rgba(png)?;
    let (width, height) = image.dimensions();

    // Fixed names, because the handlers below stay for as long as the app runs,
    // while the icon can be turned off and on again.
    let menu = Menu::new();
    menu.append_items(&[
        &MenuItem::with_id("open", OPEN, true, None),
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id("quit", QUIT, true, None),
    ])?;
    let sender = commands.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        let command = if event.id == "quit" { Command::Quit } else { Command::Show };
        sender.send(command).ok();
    })));
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left, button_state: MouseButtonState::Up, ..
        } = event
            && !is_macos
        {
            commands.send(Command::Show).ok();
        }
    }));

    let icon = Icon::from_rgba(image.into_raw(), width, height)?;
    let builder = TrayIconBuilder::new();
    // macOS colours a template to suit the menu bar.
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(icon);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_icon(icon);
    let icon = builder
        .with_menu(Box::new(menu))
        // A click opens the menu in the macOS menu bar, and the app on Windows.
        .with_menu_on_left_click(is_macos)
        .with_tooltip("Copydb")
        .build()?;
    Ok(Tray { _icon: icon })
}

/// Removes the icon when dropped.
#[cfg(target_os = "linux")]
pub struct Tray {
    handle: ksni::Handle<Item>,
}

#[cfg(target_os = "linux")]
impl Drop for Tray {
    fn drop(&mut self) {
        drop(self.handle.shutdown());
    }
}

#[cfg(target_os = "linux")]
struct Item {
    commands: Commands,
    icon: ksni::Icon,
}

#[cfg(target_os = "linux")]
impl ksni::Tray for Item {
    fn id(&self) -> String {
        "copydb".into()
    }

    fn title(&self) -> String {
        "Copydb".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![self.icon.clone()]
    }

    fn activate(&mut self, _: i32, _: i32, _: Option<String>) {
        self.commands.send(Command::Show).ok();
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        let item = |label: &str, command| {
            ksni::menu::StandardItem {
                label: label.into(),
                activate: Box::new(move |this: &mut Self, _| {
                    this.commands.send(command).ok();
                }),
                ..Default::default()
            }
            .into()
        };
        vec![item(OPEN, Command::Show), ksni::MenuItem::Separator, item(QUIT, Command::Quit)]
    }
}

/// Fails on desktops that show no such icons, such as GNOME without an extension.
#[cfg(target_os = "linux")]
pub async fn create(commands: Commands) -> Result<Tray> {
    use anyhow::Context as _;
    use ksni::TrayMethods as _;

    let image = icon_rgba(include_bytes!("../../icon/tray-color.png"))?;
    let (width, height) = image.dimensions();
    let argb = image.pixels().flat_map(|pixel| {
        let [red, green, blue, alpha] = pixel.0;
        [alpha, red, green, blue]
    });
    let icon = ksni::Icon { width: width as i32, height: height as i32, data: argb.collect() };
    let item = Item { commands, icon };
    let handle = crate::service::runtime()
        .spawn(async move { item.spawn().await })
        .await?
        .context("this desktop has no notification area")?;
    Ok(Tray { handle })
}
