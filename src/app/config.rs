//! トークン・設定・言語・テーマのファイルと、外のアプリ（ファイル選択・URL・フォルダ）を開くこと
//! （app.rs から分けたもの。App の外のただの関数と型）

use super::*;

pub fn token_path(profile: Option<&str>) -> PathBuf {
    crate::profile::account_dir(profile).join("token")
}

/// 設定フォルダの親。テスト中は本物の設定（トークン・settings.json・テーマ）に触らないよう一時フォルダにする
pub fn config_root() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("riscord-test-config-{}", std::process::id()));
    }
    if crate::demo::enabled() {
        // デモでは本物の設定・トークンを読み書きしない
        return std::env::temp_dir().join(format!("riscord-demo-config-{}", std::process::id()));
    }
    dirs::config_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// 控え（起動用のスナップショット・アイコン）を置くフォルダの親。テスト・デモでは本物に触らない
pub fn cache_root() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("riscord-test-cache-{}", std::process::id()));
    }
    if crate::demo::enabled() {
        return std::env::temp_dir().join(format!("riscord-demo-cache-{}", std::process::id()));
    }
    dirs::cache_dir().unwrap_or_else(config_root)
}

pub fn load_token(profile: Option<&str>) -> Option<String> {
    std::fs::read_to_string(token_path(profile))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn save_token(profile: Option<&str>, token: &str) -> std::io::Result<()> {
    use std::io::Write;
    let p = token_path(profile);
    std::fs::create_dir_all(p.parent().unwrap())?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600); // 自分だけ読める
    }
    // Windows では ACL を設定せず、置き場所（%APPDATA% の下）から継承した ACL のままにする。
    // 既定では本人・SYSTEM・Administrators だけが読める。本人だけに絞るには windows-sys を直接の依存に
    // 加える必要があるので、今は見送っている（OS の資格情報ストアへの移行も、ログアウトされる利用者が出るため将来の課題）
    let mut file = opts.open(&p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.set_len(0)?;
    file.write_all(token.as_bytes())
}

#[cfg(all(test, unix))]
#[test]
fn saving_token_restricts_existing_file_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let profile = Some("token-permissions-test");
    let path = token_path(profile);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "old token").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    save_token(profile, "new token").unwrap();

    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new token");
    std::fs::remove_file(path).unwrap();
}

/// ローカルのサーバーフォルダ。Discord の設定とは同期しない。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct GuildFolder {
    pub id: String,
    pub name: String,
    pub color: u32,
    pub collapsed: bool,
    pub guild_ids: Vec<String>,
}

impl Default for GuildFolder {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            color: 0x5865f2,
            collapsed: false,
            guild_ids: Vec::new(),
        }
    }
}

// ---- 設定 ----
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled_plugins: Vec<String>,
    pub zoom: f32,
    pub font_size: f32,
    /// 設定画面で選んだフォント（ファミリー名）。空ならテーマか既定のフォント
    pub font: String,
    pub compact: bool,
    /// スクロールの速さ（既定に掛ける倍率）。マウスホイールとタッチパッドで別
    pub wheel_speed: f32,
    pub touchpad_speed: f32,
    /// テーマ: "builtin:black" などの組み込み、または themes/ のファイル名
    pub theme: String,
    /// 設定画面で色ごとに変えたもの（キー → #rrggbb）。テーマより優先
    pub color_overrides: std::collections::BTreeMap<String, String>,
    /// 設定画面で指定したチャット欄の背景画像（テーマより優先）
    pub background: theme::Background,
    pub status: String,
    /// アクティビティに「Riscord をプレイ中」を出す
    pub show_activity: bool,
    /// 次に開始する画面共有の画質
    pub stream_quality: crate::golive::media::QualityPreset,
    // ---- 音声 ----
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// true = プッシュトゥトーク
    pub ptt: bool,
    pub ptt_key: Option<String>,
    /// 音声検出のしきい値 (dB)
    pub vad_db: f32,
    /// マイクのノイズ抑制（RNNoise）
    pub noise_suppression: bool,
    pub in_gain: f32,
    pub out_gain: f32,
    pub self_mute: bool,
    pub self_deaf: bool,
    /// サーバーレールの並び（ドラッグで並べ替えたもの）。ここにないサーバー（新しく入ったもの）は前に元の順で並ぶ。
    /// Riscord の中だけの並びで、Discord の設定には書かない
    pub guild_order: Vec<String>,
    pub guild_folders: Vec<GuildFolder>,
    /// 閉じているチャンネルカテゴリ
    pub collapsed_categories: std::collections::BTreeSet<String>,
    /// この端末のチャンネル一覧で非表示にした ID
    pub hidden_channels: std::collections::BTreeSet<String>,
    /// ミュートしたチャンネルを隠すサーバー
    pub hide_muted_guilds: std::collections::BTreeSet<String>,
    /// サーバーごとに最後に開いたチャンネル（DM はキー ""）
    pub last_channels: std::collections::BTreeMap<String, String>,
    /// チャンネル一覧・メンバー一覧の横幅（境界をドラッグして変える。0 は既定の幅）
    pub channel_pane_width: f32,
    pub member_pane_width: f32,
    /// サポートサーバーへの参加の案内で「もう表示しない」を選んだ（アプリ全体で一つ）。
    /// 前の版の support_asked は読まない（未参加ならまた案内する）
    pub support_prompt_dismissed: bool,
    /// 許可した場合のみ匿名の利用端末数を送信する
    pub usage_stats: bool,
}

impl Settings {
    pub fn channel_hidden(&self, channel: &Channel) -> bool {
        self.hidden_channels.contains(&channel.id)
            || channel
                .parent_id
                .as_ref()
                .is_some_and(|id| self.hidden_channels.contains(id))
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled_plugins: Vec::new(),
            zoom: 1.0,
            font_size: 16.0,
            font: String::new(),
            compact: false,
            // 1ノッチ 100px（ブラウザ版 Discord と同じくらい）
            wheel_speed: 2.5,
            touchpad_speed: 2.0,
            theme: "builtin:black".into(),
            color_overrides: Default::default(),
            background: Default::default(),
            status: "online".into(),
            show_activity: true,
            stream_quality: Default::default(),
            input_device: None,
            output_device: None,
            ptt: false,
            ptt_key: None,
            vad_db: -40.0,
            noise_suppression: false,
            in_gain: 1.0,
            out_gain: 1.0,
            self_mute: false,
            self_deaf: false,
            guild_order: Vec::new(),
            guild_folders: Vec::new(),
            collapsed_categories: Default::default(),
            last_channels: Default::default(),
            hidden_channels: Default::default(),
            hide_muted_guilds: Default::default(),
            channel_pane_width: PANE_DEFAULT,
            member_pane_width: PANE_DEFAULT,
            support_prompt_dismissed: false,
            usage_stats: true,
        }
    }
}

pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

pub fn lin_to_db(v: f32) -> f32 {
    20.0 * v.max(1e-6).log10()
}

pub fn settings_path(profile: Option<&str>) -> PathBuf {
    token_path(profile).with_file_name("settings.json")
}

/// ペインの横幅（チャンネル一覧・メンバー一覧）
pub const PANE_DEFAULT: f32 = 240.0;
pub const CHANNEL_PANE_RANGE: (f32, f32) = (160.0, 480.0);
pub const MEMBER_PANE_RANGE: (f32, f32) = (180.0, 480.0);
/// サーバーレールの幅
pub const RAIL_W: f32 = 72.0;
/// 横に並べるペインを広げても、チャット欄にはこれだけ残す
pub const MIN_CHAT_W: f32 = 360.0;
/// これより狭い画面ではチャンネル一覧を重ねて出す（幅を取り合わない）
pub const COMPACT_W: f32 = 700.0;

pub(crate) fn pane_clamp(w: f32, (lo, hi): (f32, f32)) -> f32 {
    if w > 0.0 && w.is_finite() {
        w.clamp(lo, hi)
    } else {
        PANE_DEFAULT
    }
}

/// 保存した横幅を、画面に収まる実際の幅にする。メンバー一覧が横に並ぶときは mem に保存した幅を渡す。
/// チャット欄が MIN_CHAT_W より狭くなるなら、先にメンバー一覧、次にチャンネル一覧を最小まで縮める
pub fn fit_panes(screen_w: f32, ch: f32, mem: Option<f32>) -> (f32, f32) {
    let mut ch = pane_clamp(ch, CHANNEL_PANE_RANGE);
    let mut mem = mem.map_or(0.0, |m| pane_clamp(m, MEMBER_PANE_RANGE));
    if screen_w < COMPACT_W {
        return (ch, mem);
    }
    let mut over = ch + mem - (screen_w - RAIL_W - MIN_CHAT_W);
    if over > 0.0 && mem > 0.0 {
        let m = (mem - over).max(MEMBER_PANE_RANGE.0);
        over -= mem - m;
        mem = m;
    }
    if over > 0.0 {
        ch = (ch - over).max(CHANNEL_PANE_RANGE.0);
    }
    (ch, mem)
}

pub fn load_settings(profile: Option<&str>) -> Settings {
    let p = settings_path(profile);
    let read = |path: &std::path::Path| {
        std::fs::read(path)
            .ok()
            .and_then(|s| serde_json::from_slice(&s).ok())
    };
    if let Some(settings) = read(&p) {
        return settings;
    }
    if p.exists() {
        eprintln!(
            "設定を読めませんでした。バックアップから復旧します: {}",
            p.display()
        );
    }
    read(&p.with_extension("json.bak")).unwrap_or_default()
}

pub fn save_settings(profile: Option<&str>, s: &Settings) -> std::io::Result<()> {
    let p = settings_path(profile);
    std::fs::create_dir_all(p.parent().unwrap())?;
    let bytes = serde_json::to_vec_pretty(s)?;
    let tmp = p.with_extension("json.tmp");
    crate::cache::write_private(&tmp, &bytes)?;
    if let Ok(old) = std::fs::read(&p) {
        if serde_json::from_slice::<Settings>(&old).is_ok() {
            let backup_tmp = p.with_extension("json.bak.tmp");
            crate::cache::write_private(&backup_tmp, &old)?;
            std::fs::rename(backup_tmp, p.with_extension("json.bak"))?;
        }
    }
    std::fs::rename(tmp, p)
}

fn language_path() -> PathBuf {
    // 言語は全アカウントで共通
    crate::profile::shared_dir().join("language")
}

/// 起動時に保存した言語を読む。まだ選んでいなければ、前から使っている人（設定ファイルがある）は日本語、
/// 初めての人は OS の言語に合わせる
pub fn init_language() {
    let saved = std::fs::read_to_string(language_path())
        .ok()
        .and_then(|s| crate::i18n::parse_setting(&s));
    let setting = match saved {
        Some(s) => s,
        None if settings_path(None).exists() => crate::i18n::JA,
        None => crate::i18n::AUTO,
    };
    crate::i18n::set_setting(setting);
}

/// 設定画面で選んだ言語に切り替えて保存する
pub fn choose_language(setting: &'static str) -> std::io::Result<()> {
    crate::i18n::set_setting(setting);
    let path = language_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, setting)
}

pub fn themes_dir() -> PathBuf {
    // テーマはどのプロファイル（アカウント）でも共有する
    theme::themes_dir(&crate::profile::shared_dir())
}

/// themes/ の中身が変わったら知らせる（1秒ごとに更新時刻を見るだけの軽いスレッド）
pub fn watch_themes(ctx: Waker) -> Receiver<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let dir = themes_dir();
    let stamp = move || -> Vec<(PathBuf, std::time::SystemTime)> {
        let mut v: Vec<_> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.path(), e.metadata().ok()?.modified().ok()?)))
            .collect();
        v.sort();
        v
    };
    let _ = std::thread::Builder::new()
        .name("theme-watch".into())
        .spawn(move || {
            let mut last = stamp();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let now = stamp();
                if now != last {
                    last = now;
                    if tx.send(()).is_err() {
                        return;
                    }
                    ctx.wake();
                }
            }
        });
    rx
}

/// OS のファイル選択ダイアログを別スレッドで開く（開いている間も画面を止めない）。選ばれたファイルが届く（取り消しなら空）
pub fn spawn_file_dialog(
    ctx: &Waker,
    title: &str,
    many: bool,
    filter: Option<(&str, &[&str])>,
) -> Receiver<Vec<PathBuf>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let ctx = ctx.clone();
    let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
    if let Some((name, exts)) = filter {
        dialog = dialog.add_filter(name, exts);
    }
    std::thread::spawn(move || {
        // Linux では xdg-desktop-portal と D-Bus でやり取りするので、その間だけ小さなランタイムを使う
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let paths: Vec<PathBuf> = if many {
            rt.block_on(dialog.pick_files())
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        } else {
            rt.block_on(dialog.pick_file())
                .into_iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        };
        let _ = tx.send(paths);
        ctx.wake();
    });
    rx
}

/// 開いてよい URL か（http(s) と steam のみ。file: や UNC パスなどは開かない）
pub fn url_allowed(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://") || url.starts_with("steam://")
}

/// GPUI の cx.open_url の代わり。埋め込みなど外から来た URL もあるので、必ず url_allowed を通す
pub fn open_link(cx: &mut gpui::App, url: &str) {
    if url_allowed(url) {
        cx.open_url(url);
    }
}

/// URL を既定のアプリで開く（http(s) と steam のみ）
pub fn open_url(url: &str) {
    if !url_allowed(url) {
        return;
    }
    #[cfg(windows)]
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// フォルダをファイルマネージャで開く
pub fn open_folder(path: &std::path::Path) {
    let _ = std::fs::create_dir_all(path);
    open_file(path);
}

/// ファイルを既定のアプリで開く
pub fn open_file(path: &std::path::Path) {
    #[cfg(windows)]
    let cmd = "explorer";
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = "xdg-open";
    let _ = std::process::Command::new(cmd).arg(path).spawn();
}
