//! つなぐ先のサービス。Discord のほかに、Discord に近い API を持つ Fluxer（https://fluxer.app）にもつなげる。
//! プロファイル（区画）ごとに service.json で持つ。無ければ Discord（今までのアカウントはそのまま）
//!
//! Fluxer の接続先はインスタンスの /.well-known/fluxer で教わる（自前のサーバーにもつなげるように）。
//! 教わった API にはトークンを送るので、https / wss のものだけ使う
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 既定の Fluxer インスタンス（公式）
pub const FLUXER_DEFAULT_INSTANCE: &str = "fluxer.app";

const DISCORD_API: &str = "https://discord.com/api/v10";
/// zlib-stream: READY などの大きいペイロードを圧縮して受け取る（展開は Inflater）
const DISCORD_GATEWAY: &str = "wss://gateway.discord.gg/?v=10&encoding=json&compress=zlib-stream";
const DISCORD_CDN: &str = "https://cdn.discordapp.com";

/// Fluxer の接続先（/.well-known/fluxer の endpoints から）
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoints {
    /// 利用者が入れたインスタンス（例: fluxer.app）。ログイン画面に出し直す用
    pub instance: String,
    /// REST の土台（例: https://fluxer.com/api）。この後ろに /v1 を付けて使う
    pub api: String,
    /// ゲートウェイ（例: wss://gateway.fluxer.com）
    pub gateway: String,
    /// 利用者のアップロードした画像（アバター・アイコン・絵文字・添付）
    pub media: String,
    /// アプリ同梱の画像（既定のアバターなど）
    #[serde(default)]
    pub static_cdn: String,
    /// Web 版（チャンネルのリンクを作る用）
    #[serde(default)]
    pub webapp: String,
    /// 招待リンクの土台（例: https://fluxer.gg）
    #[serde(default)]
    pub invite: String,
    /// シングルサインオン（ブラウザで外部のアカウントにログインする）。使えないサーバーでは None
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sso: Option<Sso>,
}

/// サーバーのシングルサインオンの設定（/.well-known/fluxer の sso）
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sso {
    /// ボタンの文言（例: Login with Kairun Accounts）。無ければ提供元の名前から作る
    pub label: String,
    /// SSO でしかログインできない（パスワードでは入れない）
    pub enforced: bool,
}

impl Endpoints {
    /// ブラウザでログインして、このハンドオフのコードを承認してもらう URL。
    /// 公式のデスクトップ版と同じ形（{webapp}/login?handoff=1&code=…&api=…、SSO なら &sso=1）
    pub fn browser_login_url(&self, code: &str) -> Option<String> {
        let mut url = reqwest::Url::parse(&self.webapp).ok()?;
        if url.scheme() != "https" {
            return None;
        }
        let api = reqwest::Url::parse(&self.api)
            .ok()?
            .origin()
            .ascii_serialization();
        url.set_path(&format!("{}/login", url.path().trim_end_matches('/')));
        {
            let mut q = url.query_pairs_mut();
            q.clear();
            q.append_pair("handoff", "1")
                .append_pair("code", code)
                .append_pair("api", &api);
            if self.sso.is_some() {
                q.append_pair("sso", "1");
            }
        }
        Some(url.into())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Service {
    #[default]
    Discord,
    Fluxer(Endpoints),
}

/// 画像の URL を組み立てる先（区画ごとに違う）。軽く渡せるよう &'static str にしてある
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cdn {
    /// 末尾の / なし（例: https://cdn.discordapp.com）
    pub media: &'static str,
    /// 既定のアバターなどの置き場（Fluxer のみ）
    pub static_cdn: &'static str,
    pub fluxer: bool,
}

impl Default for Cdn {
    fn default() -> Self {
        Cdn::DISCORD
    }
}

impl Cdn {
    pub const DISCORD: Cdn = Cdn {
        media: DISCORD_CDN,
        static_cdn: DISCORD_CDN,
        fluxer: false,
    };

    /// アバター・アイコンなど、ハッシュ入りで中身の変わらない画像の URL か（ディスクに控えてよいか）
    pub fn is_kept_icon(uri: &str) -> bool {
        const KEPT: [&str; 6] = [
            "/avatars/",
            "/embed/avatars/",
            "/icons/",
            "/channel-icons/",
            "/avatar-decoration-presets/",
            "/guilds/",
        ];
        let known = std::iter::once(DISCORD_CDN).chain(interned_media());
        for base in known {
            if let Some(rest) = uri.strip_prefix(base) {
                return KEPT.iter().any(|k| rest.starts_with(k));
            }
        }
        false
    }
}

/// 一度でも使った Fluxer の画像サーバー（Cdn に &'static str で持たせるため、名前ごとに一度だけ確保する）
static INTERNED: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);

fn intern(s: &str) -> &'static str {
    let mut g = INTERNED.lock().unwrap();
    let set = g.get_or_insert_with(HashSet::new);
    if let Some(&found) = set.get(s) {
        return found;
    }
    let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
    set.insert(leaked);
    leaked
}

fn interned_media() -> Vec<&'static str> {
    INTERNED
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| s.iter().copied().collect())
        .unwrap_or_default()
}

#[cfg(test)]
thread_local! {
    /// テストのスレッドだけ、Discord の代わりにつなぐ手元のサーバー（REST・ゲートウェイ）
    pub static MOCK: std::cell::RefCell<Option<(String, String)>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
fn mock() -> Option<(String, String)> {
    MOCK.with(|m| m.borrow().clone())
}

impl Service {
    pub fn is_fluxer(&self) -> bool {
        matches!(self, Service::Fluxer(_))
    }

    /// 画面に出す名前
    pub fn name(&self) -> &'static str {
        match self {
            Service::Discord => "Discord",
            Service::Fluxer(_) => "Fluxer",
        }
    }

    /// REST の土台（末尾の / なし）
    pub fn api_base(&self) -> String {
        match self {
            #[cfg(test)]
            Service::Discord if mock().is_some() => mock().unwrap().0,
            Service::Discord => DISCORD_API.to_string(),
            Service::Fluxer(e) => format!("{}/v1", e.api.trim_end_matches('/')),
        }
    }

    /// 最初につなぐゲートウェイの URL（クエリ込み）。
    /// Fluxer の圧縮は zstd-stream だけなので、まずは圧縮なしでつなぐ
    pub fn gateway_url(&self) -> String {
        match self {
            #[cfg(test)]
            Service::Discord if mock().is_some() => mock().unwrap().1,
            Service::Discord => DISCORD_GATEWAY.to_string(),
            Service::Fluxer(e) => format!("{}/?v=1&encoding=json", e.gateway.trim_end_matches('/')),
        }
    }

    pub fn cdn(&self) -> Cdn {
        match self {
            Service::Discord => Cdn::DISCORD,
            Service::Fluxer(e) => Cdn {
                media: intern(e.media.trim_end_matches('/')),
                static_cdn: intern(e.static_cdn.trim_end_matches('/')),
                fluxer: true,
            },
        }
    }

    /// 招待リンク
    pub fn invite_url(&self, code: &str) -> String {
        match self {
            Service::Fluxer(e) if !e.invite.is_empty() => {
                format!("{}/{code}", e.invite.trim_end_matches('/'))
            }
            Service::Fluxer(e) => format!("{}/invite/{code}", e.webapp.trim_end_matches('/')),
            Service::Discord => format!("https://discord.gg/{code}"),
        }
    }

    /// Web 版でチャンネルを開くリンク
    pub fn channel_url(&self, guild_id: Option<&str>, channel_id: Option<&str>) -> String {
        let base = match self {
            Service::Discord => "https://discord.com",
            Service::Fluxer(e) => e.webapp.trim_end_matches('/'),
        };
        match (guild_id, channel_id) {
            (Some(g), Some(c)) => format!("{base}/channels/{g}/{c}"),
            (None, Some(c)) => format!("{base}/channels/@me/{c}"),
            _ => format!("{base}/app"),
        }
    }

    /// その機能を使えるか（Fluxer に無いものは画面から隠す）
    pub fn supports(&self, f: Feature) -> bool {
        match self {
            Service::Discord => true,
            Service::Fluxer(_) => match f {
                Feature::GoLive
                | Feature::Soundboard
                | Feature::SlashCommands
                | Feature::Search => false,
            },
        }
    }
}

/// サービスによって使えない機能
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feature {
    /// Discord の Go Live（画面共有・視聴）
    GoLive,
    Soundboard,
    SlashCommands,
    Search,
}

pub fn path(profile: Option<&str>) -> PathBuf {
    crate::profile::account_dir(profile).join("service.json")
}

/// そのプロファイルのサービス。ファイルが無い・読めないときは Discord
pub fn load(profile: Option<&str>) -> Service {
    let Ok(bytes) = std::fs::read(path(profile)) else {
        return Service::Discord;
    };
    match serde_json::from_slice::<Service>(&bytes) {
        Ok(Service::Fluxer(e)) if endpoints_are_safe(&e) => Service::Fluxer(e),
        Ok(Service::Fluxer(_)) => {
            eprintln!("service.json の接続先が https / wss ではないので使いません");
            Service::Discord
        }
        Ok(s) => s,
        Err(e) => {
            eprintln!("service.json を読めませんでした: {e}");
            Service::Discord
        }
    }
}

/// 保存する。Discord なら消す（今までと同じ状態に戻す）
pub fn save(profile: Option<&str>, service: &Service) -> std::io::Result<()> {
    let p = path(profile);
    match service {
        Service::Discord => match std::fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
        Service::Fluxer(_) => {
            std::fs::create_dir_all(p.parent().unwrap())?;
            let json = serde_json::to_vec_pretty(service).map_err(std::io::Error::other)?;
            std::fs::write(p, json)
        }
    }
}

/// 利用者が入れたインスタンス名を、/.well-known/fluxer の URL にする。
/// 「fluxer.app」「https://fluxer.app/」どちらでもよい。https 以外・パスやクエリ付きは受け付けない
pub fn well_known_url(instance: &str) -> Result<String> {
    let s = instance.trim().trim_end_matches('/');
    let host = match s.split_once("://") {
        Some(("https", rest)) => rest,
        Some(_) => bail!("https のインスタンスだけ使えます"),
        None => s,
    };
    if host.is_empty()
        || host.contains(['/', '?', '#', '@', '\\', ' '])
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    {
        bail!("インスタンスの名前が正しくありません");
    }
    Ok(format!(
        "https://{}/.well-known/fluxer",
        host.to_ascii_lowercase()
    ))
}

fn is_https(u: &str) -> bool {
    u.strip_prefix("https://")
        .is_some_and(|r| !r.is_empty() && !r.contains(['@', '#', '\\']))
}

fn is_wss(u: &str) -> bool {
    u.strip_prefix("wss://")
        .is_some_and(|r| !r.is_empty() && !r.contains(['@', '#', '\\', '?']))
}

fn endpoints_are_safe(e: &Endpoints) -> bool {
    is_https(&e.api)
        && is_wss(&e.gateway)
        && is_https(&e.media)
        && [&e.static_cdn, &e.webapp, &e.invite]
            .iter()
            .all(|u| u.is_empty() || is_https(u))
}

/// /.well-known/fluxer の中身から接続先を取り出す
pub fn parse_well_known(instance: &str, v: &Value) -> Result<Endpoints> {
    let ep = &v["endpoints"];
    let s = |k: &str| {
        ep[k]
            .as_str()
            .unwrap_or("")
            .trim_end_matches('/')
            .to_string()
    };
    // 第三者のクライアントは api_public を使う（公式の案内どおり）
    let api = Some(s("api_public"))
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| s("api"));
    let e = Endpoints {
        instance: instance.trim().to_string(),
        api,
        gateway: s("gateway"),
        media: s("media"),
        static_cdn: s("static_cdn"),
        webapp: s("webapp"),
        invite: s("invite"),
        sso: parse_sso(&v["sso"]),
    };
    if !endpoints_are_safe(&e) {
        return Err(anyhow!("インスタンスの接続先が https / wss ではありません"));
    }
    Ok(e)
}

fn parse_sso(v: &Value) -> Option<Sso> {
    if v["enabled"].as_bool() != Some(true) {
        return None;
    }
    let text = |k: &str| v[k].as_str().map(str::trim).filter(|t| !t.is_empty());
    // 提供元の名前があれば表示言語で組み立てる（button_label はサーバーの言語のまま届く）
    let label = match (text("display_name"), text("button_label")) {
        (Some(n), _) => tr!("{} でログイン", "Log in with {}", "使用 {} 登录", n),
        (None, Some(l)) => l.to_string(),
        (None, None) => tr!("SSO でログイン", "Log in with SSO", "使用 SSO 登录").to_string(),
    };
    Some(Sso {
        // ボタンからはみ出さないよう、長すぎる文言は切る
        label: label.chars().take(48).collect(),
        enforced: v["enforced"].as_bool() == Some(true),
    })
}

/// インスタンスの接続先を問い合わせる
pub async fn discover(instance: &str) -> Result<Endpoints> {
    let url = well_known_url(instance)?;
    let http = reqwest::Client::builder()
        .user_agent(crate::login::USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        // 公式は fluxer.app → api.fluxer.app へ転送される。https のままの転送だけ追う
        .redirect(reqwest::redirect::Policy::custom(|a| {
            if a.previous().len() > 5 || a.url().scheme() != "https" {
                a.stop()
            } else {
                a.follow()
            }
        }))
        .build()?;
    let v: Value = http
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    parse_well_known(instance, &v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn official() -> Value {
        json!({
            "api_code_version": 1,
            "endpoints": {
                "api": "https://web.fluxer.app/api",
                "api_public": "https://fluxer.com/api",
                "gateway": "wss://gateway.fluxer.com",
                "media": "https://fluxerusercontent.com",
                "static_cdn": "https://fluxerstatic.com",
                "invite": "https://fluxer.gg",
                "webapp": "https://fluxer.com"
            }
        })
    }

    #[test]
    fn well_known_reads_public_endpoints() {
        let e = parse_well_known("fluxer.app", &official()).unwrap();
        assert_eq!(e.api, "https://fluxer.com/api");
        let s = Service::Fluxer(e);
        assert_eq!(s.api_base(), "https://fluxer.com/api/v1");
        assert_eq!(
            s.gateway_url(),
            "wss://gateway.fluxer.com/?v=1&encoding=json"
        );
        assert_eq!(s.cdn().media, "https://fluxerusercontent.com");
        assert!(s.cdn().fluxer);
        assert_eq!(s.invite_url("abc"), "https://fluxer.gg/abc");
    }

    #[test]
    fn well_known_rejects_insecure_endpoints() {
        let mut v = official();
        v["endpoints"]["api_public"] = json!("http://fluxer.com/api");
        assert!(parse_well_known("x", &v).is_err());
        let mut v = official();
        v["endpoints"]["gateway"] = json!("ws://gateway.fluxer.com");
        assert!(parse_well_known("x", &v).is_err());
    }

    #[test]
    fn instance_names_become_well_known_urls() {
        assert_eq!(
            well_known_url("fluxer.app").unwrap(),
            "https://fluxer.app/.well-known/fluxer"
        );
        assert_eq!(
            well_known_url(" https://Chat.Example.org/ ").unwrap(),
            "https://chat.example.org/.well-known/fluxer"
        );
        assert!(well_known_url("http://fluxer.app").is_err());
        assert!(well_known_url("fluxer.app/evil").is_err());
        assert!(well_known_url("user@fluxer.app").is_err());
        assert!(well_known_url("").is_err());
    }

    #[test]
    fn missing_service_file_means_discord() {
        let s = load(Some("no-such-profile-for-service-test"));
        assert_eq!(s, Service::Discord);
        assert_eq!(s.api_base(), DISCORD_API);
        assert_eq!(s.cdn(), Cdn::DISCORD);
    }

    #[test]
    fn service_round_trips_through_json() {
        let s = Service::Fluxer(parse_well_known("fluxer.app", &official()).unwrap());
        let text = serde_json::to_string(&s).unwrap();
        assert!(text.contains("\"kind\":\"fluxer\""));
        assert_eq!(serde_json::from_str::<Service>(&text).unwrap(), s);
        assert_eq!(
            serde_json::from_str::<Service>(r#"{"kind":"discord"}"#).unwrap(),
            Service::Discord
        );
    }

    #[test]
    fn kept_icons_cover_both_services() {
        let _ = Service::Fluxer(parse_well_known("fluxer.app", &official()).unwrap()).cdn();
        assert!(Cdn::is_kept_icon(
            "https://cdn.discordapp.com/avatars/1/a.png"
        ));
        assert!(Cdn::is_kept_icon(
            "https://fluxerusercontent.com/icons/1/a.png"
        ));
        assert!(!Cdn::is_kept_icon(
            "https://fluxerusercontent.com/attachments/1/a.png"
        ));
        assert!(!Cdn::is_kept_icon("https://evil.example/avatars/1/a.png"));
    }

    /// 自前のサーバー（SSO 必須）の /.well-known/fluxer と同じ形
    fn self_hosted_sso() -> Value {
        json!({
            "endpoints": {
                "api": "https://chat.example.jp/api",
                "api_public": "https://chat.example.jp/api",
                "gateway": "wss://chat.example.jp/gateway",
                "media": "https://chat.example.jp/media",
                "static_cdn": "https://chat.example.jp",
                "invite": "https://chat.example.jp/invite",
                "webapp": "https://chat.example.jp"
            },
            "sso": {
                "enabled": true,
                "enforced": true,
                "display_name": "Example Accounts",
                "button_label": "Login with Example Accounts",
                "redirect_uri": "https://chat.example.jp/auth/sso/callback"
            }
        })
    }

    #[test]
    fn sso_settings_come_from_the_well_known() {
        crate::i18n::set(crate::i18n::Lang::Ja);
        let e = parse_well_known("chat.example.jp", &self_hosted_sso()).unwrap();
        let sso = e.sso.clone().expect("SSO が有効");
        assert!(sso.enforced);
        assert_eq!(sso.label, "Example Accounts でログイン");
        // 名前が無ければサーバーの文言、どちらも無ければ決まり文句
        let mut v = self_hosted_sso();
        v["sso"]["display_name"] = Value::Null;
        assert_eq!(
            parse_well_known("x", &v).unwrap().sso.unwrap().label,
            "Login with Example Accounts"
        );
        v["sso"]["enabled"] = false.into();
        assert_eq!(parse_well_known("x", &v).unwrap().sso, None);
        // 公式（SSO の欄が無い）
        let mut v = self_hosted_sso();
        v.as_object_mut().unwrap().remove("sso");
        assert_eq!(parse_well_known("x", &v).unwrap().sso, None);
        // 保存した service.json（sso の欄が無い古いもの）も読める
        let old = json!({"kind": "fluxer", "instance": "fluxer.app", "api": "https://fluxer.com/api",
            "gateway": "wss://gateway.fluxer.com", "media": "https://fluxerusercontent.com"});
        assert!(serde_json::from_value::<Service>(old).unwrap().is_fluxer());
    }

    #[test]
    fn browser_login_url_matches_the_official_desktop_app() {
        let e = parse_well_known("chat.example.jp", &self_hosted_sso()).unwrap();
        assert_eq!(
            e.browser_login_url("ABC123-DEF456").unwrap(),
            "https://chat.example.jp/login?handoff=1&code=ABC123-DEF456&api=https%3A%2F%2Fchat.example.jp&sso=1"
        );
        // SSO の無いサーバーでは sso=1 を付けない。api は先頭（オリジン）だけ
        let mut e = e;
        e.sso = None;
        e.webapp = "https://web.example.com/app/".into();
        e.api = "https://api.example.com/api".into();
        assert_eq!(
            e.browser_login_url("X").unwrap(),
            "https://web.example.com/app/login?handoff=1&code=X&api=https%3A%2F%2Fapi.example.com"
        );
        // Web 版が無い・https でない
        e.webapp = String::new();
        assert_eq!(e.browser_login_url("X"), None);
        e.webapp = "http://web.example.com".into();
        assert_eq!(e.browser_login_url("X"), None);
    }
}
