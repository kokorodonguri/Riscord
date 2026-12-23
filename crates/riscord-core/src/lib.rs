//! UI-independent modules shared with the desktop client.
#![cfg_attr(test, allow(clippy::field_reassign_with_default))]
#[macro_use]
#[path = "../../../src/i18n.rs"]
pub mod i18n;
#[path = "../../../src/altcha.rs"]
mod altcha;
// デスクトップだけで使う関数（Fluxer の接続先や機能の判定など）もある
#[allow(dead_code)]
#[path = "../../../src/service.rs"]
mod service;
/// service.rs が使うプロファイルの保存先。モバイルには無いので、存在しない絶対パスを返す
/// （空のパスだと作業ディレクトリの service.json を黙って読み書きしてしまう）。読み込みは「ファイルなし」、保存は失敗になる
mod profile {
    pub fn account_dir(_: Option<&str>) -> std::path::PathBuf {
        std::path::PathBuf::from("/nonexistent/riscord-mobile-has-no-profile")
    }
}
#[path = "../../../src/login.rs"]
pub mod login;
#[path = "../../../src/model.rs"]
pub mod model;
#[path = "../../../src/wake.rs"]
pub mod wake;

mod android;
// デスクトップだけで使う関数（close_command など）もある
#[allow(dead_code)]
#[path = "../../../src/gateway.rs"]
mod gateway;
#[path = "../../../src/net/guard.rs"]
mod guard;
#[path = "../../../src/net/inflate.rs"]
mod inflate;
// 統計の一部はデスクトップの設定画面だけで使う
#[allow(dead_code)]
#[path = "../../../src/net/limiter.rs"]
mod limiter;
pub mod mobile;
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../../src/net/mock.rs"]
mod mock;
#[path = "../../../src/net/rest.rs"]
pub mod rest;

#[cfg(target_os = "android")]
mod mobile_voice;
#[cfg(target_os = "android")]
#[path = "../../../src/voice.rs"]
pub mod voice;
