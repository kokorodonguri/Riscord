#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// テストでは App::default() に必要な所だけ順に入れていく書き方のほうが読みやすい
#![cfg_attr(test, allow(clippy::field_reassign_with_default))]

#[macro_use]
mod i18n;
mod altcha;
mod app;
mod cache;
mod clip;
mod color;
mod commits;
mod demo;
mod download;
mod emoji;
mod gateway;
mod golive;
mod images;
#[path = "net/inflate.rs"]
mod inflate;
mod login;
mod markdown;
mod message_log;
mod model;
mod net;
mod notify;
mod plugins;
mod profile;
mod service;
mod sound;
mod sticker;
mod theme;
mod translator;
mod ui;
mod update;
mod usage;
mod video;
mod voice;
mod wake;

fn main() {
    // 表示言語は最初に決める（二重起動のお知らせも、選んだ言語で出す）
    app::init_language();
    if !profile::acquire() {
        let label = profile::label(profile::name());
        eprintln!(
            "{}",
            tr!(
                "{label} の Riscord はもう開いています",
                "Riscord for {label} is already open",
                "{label} 的 Riscord 已经打开",
            )
        );
        return;
    }
    ui::run();
}
