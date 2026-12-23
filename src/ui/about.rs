//! The About window: version, developer and website.

use std::sync::{Arc, LazyLock};

use gpui_kit::{
    component::{ActiveTheme as _, StyledExt as _, WindowExt as _, link::Link, h_flex, v_flex},
    *,
};

const DEVELOPER: &str = "Stéphane Broquet";
const WEBSITE: &str = "https://broquet.ch";

static ICON: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(ImageFormat::Png, include_bytes!("../../icon/copydb.png").to_vec()))
});

pub fn open(window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    window.open_dialog(cx, |dialog, _, cx| {
        let muted = cx.theme().muted_foreground;
        dialog.w(px(400.)).child(
            v_flex()
                .items_center()
                .text_center()
                .gap_2()
                .p_2()
                .child(img(ICON.clone()).size(px(96.)))
                .child(div().text_xl().font_semibold().child("Copydb"))
                .child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child(concat!("Version ", env!("CARGO_PKG_VERSION"))),
                )
                .child(div().text_sm().child("Copies MySQL tables to another database or a zipped backup file"))
                .child(
                    v_flex()
                        .items_center()
                        .py_2()
                        .child(format!("Developed by {DEVELOPER}"))
                        .child(
                            Link::new("website").href(WEBSITE).child(WEBSITE.trim_start_matches("https://")),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(Link::new("source").href(env!("CARGO_PKG_REPOSITORY")).child("Source code"))
                        .child(div().text_color(muted).child("·"))
                        .child(div().text_color(muted).child("MIT License")),
                ),
        )
    });
}
