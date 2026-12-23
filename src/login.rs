//! トークンを手で貼らずにログインする方法。
//! - QR コード: 公式デスクトップ版と同じ Remote Auth。スマホの Discord アプリで読み取って承認する（パスワードを扱わない）
//! - メールアドレスとパスワード: /auth/login。二段階認証（認証アプリのコード）にも対応する
//!
//! どちらも最後に受け取るのは今までと同じユーザートークンで、それを LoginEvent::Token で渡す。
//!
//! Fluxer（src/service.rs）はメールアドレスとパスワード・二段階認証に加え、QR コードの代わりに
//! 「ハンドオフ」（ログイン済みの Fluxer でコードを承認してもらう）でログインできる。
//! ログイン時の確認（ALTCHA）は src/altcha.rs で自動で解く

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use crate::wake::Waker;
use anyhow::{anyhow, Result};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use rsa::pkcs8::EncodePublicKey;
use rsa::{Oaep, RsaPrivateKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMsg;

const API: &str = "https://discord.com/api/v9";
const REMOTE_AUTH: &str = "wss://remote-auth-gateway.discord.gg/?v=2";
/// 自分がどのクライアントかを正直に名乗る（ブラウザーや公式クライアントのふりはしない）
pub const USER_AGENT: &str = concat!(
    "Riscord/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/kokorodonguri/riscord)"
);

pub enum LoginEvent {
    /// QR コードにする URL（https://discord.com/ra/…）
    QrUrl(String),
    /// スマホで読み取られた。スマホ側で承認されるのを待っている
    QrScanned {
        name: String,
        avatar_url: Option<String>,
    },
    /// QR コードの期限切れ・スマホ側での取り消し。説明を添える（作り直せる）
    QrEnded(String),
    /// ログインできた
    Token(String),
    /// Fluxer にログインできた（つなぐ先と一緒に渡す）
    FluxerToken {
        token: String,
        endpoints: crate::service::Endpoints,
    },
    /// Fluxer のハンドオフのコード（ログイン済みの Fluxer で承認してもらう）。
    /// browser はブラウザでログインしてそのまま承認する URL、sso はサーバーのシングルサインオン
    HandoffCode {
        code: String,
        browser: Option<String>,
        sso: Option<crate::service::Sso>,
    },
    /// 途中経過の案内（新しい場所からのログインをメールで承認するのを待っている、など）。まだ続く
    Notice(String),
    /// 二段階認証のコードが要る（ticket を MFA の送信に使う）
    Mfa { ticket: String },
    /// 失敗した理由（利用者向け）
    Error(String),
}

#[derive(Clone)]
struct Tx {
    tx: Sender<LoginEvent>,
    ctx: Waker,
}

impl Tx {
    fn send(&self, e: LoginEvent) -> bool {
        let ok = self.tx.send(e).is_ok();
        self.ctx.wake();
        ok
    }
}

fn spawn<F>(ctx: &Waker, f: impl FnOnce(Tx) -> F + Send + 'static) -> Receiver<LoginEvent>
where
    F: std::future::Future<Output = ()>,
{
    let (tx, rx) = channel();
    let tx = Tx {
        tx,
        ctx: ctx.clone(),
    };
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio");
        rt.block_on(f(tx));
    });
    rx
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("http")
}

// ---- QR コード ----

/// QR コードでのログインを始める。cancel を true にすると止まる（画面を離れたとき・ログインできたとき）
pub fn start_qr(ctx: &Waker) -> (Receiver<LoginEvent>, Arc<AtomicBool>) {
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    let rx = spawn(ctx, move |tx| async move {
        if let Err(e) = remote_auth(&tx, &c).await {
            if !c.load(Relaxed) {
                eprintln!("QR ログイン失敗: {}", error_summary(&e));
                tx.send(LoginEvent::QrEnded(
                    tr!(
                        "QR コードを用意できませんでした。通信状態を確認して、作り直してください。",
                        "Couldn't prepare the QR code. Check your connection and regenerate it.",
                        "无法准备二维码。请检查网络连接后重新生成。"
                    )
                    .into(),
                ));
            }
        }
    });
    (rx, cancel)
}

/// QR ログインの失敗をログに出すための短い要約。応答の本文・チケット・トークンが混ざらないよう、
/// エラーの種類と HTTP の状態だけにする
fn error_summary(e: &anyhow::Error) -> String {
    use tokio_tungstenite::tungstenite::Error as WsError;
    for cause in e.chain() {
        if let Some(r) = cause.downcast_ref::<reqwest::Error>() {
            return reqwest_summary(r);
        }
        if let Some(w) = cause.downcast_ref::<WsError>() {
            return match w {
                WsError::Http(resp) => format!("WebSocket HTTP {}", resp.status().as_u16()),
                _ => "WebSocket の通信エラー".into(),
            };
        }
        if cause.is::<serde_json::Error>() {
            return "応答の JSON を読めない".into();
        }
        if cause.is::<base64::DecodeError>() {
            return "Base64 を読めない".into();
        }
        if cause.is::<std::string::FromUtf8Error>() {
            return "UTF-8 として読めない".into();
        }
        if cause.is::<rsa::Error>() {
            return "鍵の生成・復号に失敗".into();
        }
    }
    // 残りは remote_auth の中で anyhow! で作った決まった文言か、鍵や URL の組み立ての失敗で、
    // 応答の中身は入らない
    e.to_string()
}

/// reqwest の失敗の要約（URL や本文は出さない）
fn reqwest_summary(e: &reqwest::Error) -> String {
    if let Some(status) = e.status() {
        return format!("HTTP {}", status.as_u16());
    }
    let kind = if e.is_timeout() {
        "期限切れ"
    } else if e.is_connect() {
        "接続できない"
    } else if e.is_decode() {
        "応答を読めない"
    } else if e.is_body() {
        "本文の送受信に失敗"
    } else {
        "通信エラー"
    };
    kind.into()
}

async fn remote_auth(tx: &Tx, cancel: &AtomicBool) -> Result<()> {
    // 鍵の生成は少し重いので、接続より先に済ませる
    let key =
        tokio::task::spawn_blocking(|| RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048)).await??;
    let der = key.to_public_key().to_public_key_der()?;
    let public = STANDARD.encode(der.as_bytes());
    // Discord が返す fingerprint は公開鍵（DER）の SHA-256 を URL 用 Base64 にしたもの
    let expected_fingerprint = URL_SAFE_NO_PAD.encode(Sha256::digest(der.as_bytes()));
    let decrypt = |b64: &str| -> Result<Vec<u8>> {
        Ok(key.decrypt(Oaep::new::<Sha256>(), &STANDARD.decode(b64)?)?)
    };

    let mut req = REMOTE_AUTH.into_client_request()?;
    // Origin が discord.com でないと接続を断られる
    req.headers_mut()
        .insert("Origin", "https://discord.com".parse()?);
    // 通信が止まったときにスレッドが残り続けないよう、接続には期限を付ける
    let (ws, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(req),
    )
    .await
    .map_err(|_| anyhow!("remote auth connect timed out"))??;
    let (mut write, mut read) = ws.split();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(40));
    heartbeat.tick().await;

    loop {
        if cancel.load(Relaxed) {
            return Ok(());
        }
        let msg = tokio::select! {
            _ = heartbeat.tick() => {
                write.send(WsMsg::Text(json!({ "op": "heartbeat" }).to_string().into())).await?;
                continue;
            }
            // 取り消しに気づけるよう、何も届かなくても時々見に行く
            _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
            m = read.next() => m,
        };
        let text = match msg {
            Some(Ok(WsMsg::Text(t))) => t.to_string(),
            Some(Ok(WsMsg::Close(_))) | None => {
                tx.send(LoginEvent::QrEnded(
                    tr!(
                        "QR コードの期限が切れました。作り直してください。",
                        "The QR code has expired. Please regenerate it.",
                        "二维码已过期。请重新生成。"
                    )
                    .into(),
                ));
                return Ok(());
            }
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(e.into()),
        };
        let v: Value = serde_json::from_str(&text)?;
        match v["op"].as_str().unwrap_or("") {
            "hello" => {
                if let Some(ms) = v["heartbeat_interval"].as_u64() {
                    if ms == 0 {
                        return Err(anyhow!(
                            "{}",
                            tr!(
                                "無効な heartbeat interval",
                                "Invalid heartbeat interval",
                                "无效的 heartbeat interval",
                            )
                        ));
                    }
                    heartbeat = tokio::time::interval(Duration::from_millis(ms));
                    heartbeat.tick().await;
                }
                write
                    .send(WsMsg::Text(
                        json!({ "op": "init", "encoded_public_key": public })
                            .to_string()
                            .into(),
                    ))
                    .await?;
            }
            "nonce_proof" => {
                let nonce = decrypt(v["encrypted_nonce"].as_str().ok_or_else(|| {
                    anyhow!("{}", tr!("nonce がない", "Missing nonce", "缺少 nonce",))
                })?)?;
                let proof = URL_SAFE_NO_PAD.encode(Sha256::digest(&nonce));
                write
                    .send(WsMsg::Text(
                        json!({ "op": "nonce_proof", "proof": proof })
                            .to_string()
                            .into(),
                    ))
                    .await?;
            }
            "pending_remote_init" => {
                let fp = v["fingerprint"].as_str().ok_or_else(|| {
                    anyhow!(
                        "{}",
                        tr!(
                            "fingerprint がない",
                            "Missing fingerprint",
                            "缺少 fingerprint",
                        )
                    )
                })?;
                // 自分の鍵に対する応答か確かめる（違う鍵の QR を出さない）
                if fp != expected_fingerprint {
                    return Err(anyhow!("remote auth fingerprint mismatch"));
                }
                if !tx.send(LoginEvent::QrUrl(format!("https://discord.com/ra/{fp}"))) {
                    return Ok(());
                }
            }
            "pending_ticket" => {
                // 「ユーザーID:識別番号:アバター:ユーザー名」。読めないときは「読み取り済み」の表示だけ飛ばして続ける
                let Some(payload) = v["encrypted_user_payload"]
                    .as_str()
                    .and_then(|b| decrypt(b).ok())
                    .and_then(|b| String::from_utf8(b).ok())
                else {
                    continue;
                };
                let parts: Vec<&str> = payload.splitn(4, ':').collect();
                let (id, avatar, name) = (
                    parts.first().copied().unwrap_or(""),
                    parts.get(2).copied().unwrap_or(""),
                    parts.get(3).copied().unwrap_or(""),
                );
                let avatar_url = (!avatar.is_empty() && avatar != "0").then(|| {
                    format!("https://cdn.discordapp.com/avatars/{id}/{avatar}.png?size=128")
                });
                tx.send(LoginEvent::QrScanned {
                    name: name.to_string(),
                    avatar_url,
                });
            }
            "pending_login" => {
                let ticket = v["ticket"].as_str().ok_or_else(|| {
                    anyhow!("{}", tr!("ticket がない", "Missing ticket", "缺少 ticket",))
                })?;
                let r: Value = http()
                    .post(format!("{API}/users/@me/remote-auth/login"))
                    .json(&json!({ "ticket": ticket }))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                let token =
                    String::from_utf8(decrypt(r["encrypted_token"].as_str().ok_or_else(
                        || anyhow!("{}", tr!("token がない", "Missing token", "缺少 token",)),
                    )?)?)?;
                tx.send(LoginEvent::Token(token));
                return Ok(());
            }
            // 古い手順（トークンが直接届く）
            "pending_finish" | "finish" if v["encrypted_token"].is_string() => {
                let token = String::from_utf8(decrypt(v["encrypted_token"].as_str().unwrap())?)?;
                tx.send(LoginEvent::Token(token));
                return Ok(());
            }
            "cancel" => {
                tx.send(LoginEvent::QrEnded(
                    tr!("スマホでログインが取り消されました。もう一度読み取るには作り直してください。", "Login was canceled on your phone. Regenerate the code to scan again.", "已在手机上取消登录。要再次扫描，请重新生成二维码。")
                        .into(),
                ));
                return Ok(());
            }
            _ => {}
        }
    }
}

/// QR コードの白黒のマス目（true = 黒）。1辺のマス数と、行ごとに並べた値
pub fn qr_modules(url: &str) -> Option<(usize, Vec<bool>)> {
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    let colors = code
        .to_colors()
        .into_iter()
        .map(|c| c == qrcode::Color::Dark)
        .collect();
    Some((code.width(), colors))
}

// ---- メールアドレスとパスワード ----

/// fluxer が Some（インスタンス名）なら Fluxer に、None なら Discord にログインする
pub fn password(
    ctx: &Waker,
    fluxer: Option<String>,
    login: String,
    password: String,
) -> Receiver<LoginEvent> {
    if let Some(instance) = fluxer {
        return spawn(ctx, move |tx| async move {
            fluxer::password(&tx, &instance, login, password).await
        });
    }
    spawn(ctx, move |tx| async move {
        let body = json!({ "login": login, "password": password, "undelete": false, "login_source": null, "gift_code_sku_id": null });
        tx.send(match post(&format!("{API}/auth/login"), &body).await {
            Ok(v) => match (v["token"].as_str(), v["ticket"].as_str()) {
                (Some(t), _) => LoginEvent::Token(t.to_string()),
                (None, Some(ticket)) if v["mfa"].as_bool() == Some(true) => {
                    if v["totp"].as_bool() == Some(false) {
                        LoginEvent::Error(tr!("このアカウントの二段階認証（SMS・セキュリティキー）には対応していません。QR コードでログインしてください。", "Two-factor authentication by SMS or security key isn't supported for this account. Please log in with the QR code.", "不支持此账号的两步验证（短信、安全密钥）。请使用二维码登录。").into())
                    } else {
                        LoginEvent::Mfa { ticket: ticket.to_string() }
                    }
                }
                _ => LoginEvent::Error(tr!("ログインできませんでした。QR コードでのログインを試してください。", "Couldn't log in. Try logging in with the QR code.", "无法登录。请尝试用二维码登录。").into()),
            },
            Err(e) => LoginEvent::Error(e),
        });
    })
}

/// 二段階認証のコード（認証アプリの6桁、またはバックアップコード）を送る
pub fn mfa(
    ctx: &Waker,
    fluxer: Option<String>,
    ticket: String,
    code: String,
) -> Receiver<LoginEvent> {
    spawn(ctx, move |tx| async move {
        let code: String = code
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .collect();
        if let Some(instance) = fluxer {
            return fluxer::mfa(&tx, &instance, ticket, code).await;
        }
        let body = json!({ "code": code, "ticket": ticket, "login_source": null, "gift_code_sku_id": null });
        tx.send(match post(&format!("{API}/auth/mfa/totp"), &body).await {
            Ok(v) => match v["token"].as_str() {
                Some(t) => LoginEvent::Token(t.to_string()),
                None => LoginEvent::Error(
                    tr!(
                        "ログインできませんでした。最初からやり直してください。",
                        "Couldn't log in. Please start over.",
                        "无法登录。请从头开始。"
                    )
                    .into(),
                ),
            },
            Err(e) => LoginEvent::Error(e),
        });
    })
}

/// JSON を送り、成功なら応答を返す。失敗なら利用者向けの理由
async fn post(url: &str, body: &Value) -> std::result::Result<Value, String> {
    /// 429 の Retry-After が明ける時刻。それまではボタンを押されても送らない
    static BLOCKED_UNTIL: std::sync::Mutex<Option<std::time::Instant>> =
        std::sync::Mutex::new(None);
    let blocked = || BLOCKED_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    if blocked().is_some_and(|t| t > std::time::Instant::now()) {
        return Err(login_error_text(429, &Value::Null));
    }
    let r = http().post(url).json(body).send().await.map_err(|e| {
        eprintln!("ログイン通信失敗: {}", reqwest_summary(&e));
        tr!(
            "Discord に接続できませんでした。通信状態を確認してください。",
            "Couldn't connect to Discord. Check your connection.",
            "无法连接到 Discord。请检查网络连接。"
        )
        .to_string()
    })?;
    let status = r.status().as_u16();
    let header = r
        .headers()
        .get("retry-after")
        .and_then(|h| h.to_str().ok()?.trim().parse::<f64>().ok());
    let v: Value = r.json().await.unwrap_or_default();
    if (200..300).contains(&status) {
        return Ok(v);
    }
    if status == 429 {
        let secs = header
            .unwrap_or(0.0)
            .max(v["retry_after"].as_f64().unwrap_or(0.0));
        // 読めない・0 のときは 60 秒
        let secs = if secs > 0.0 { secs.min(86_400.0) } else { 60.0 };
        *blocked() = Some(std::time::Instant::now() + Duration::from_secs_f64(secs));
    }
    // 本文には CAPTCHA のトークンやチケットが入るので、ログには状態と code だけ出す
    eprintln!(
        "ログイン失敗: {status} code={}",
        v.get("code")
            .map_or_else(|| "-".to_string(), Value::to_string)
    );
    Err(login_error_text(status, &v))
}

/// ログインの失敗を利用者向けの言葉にする
pub fn login_error_text(status: u16, v: &Value) -> String {
    let raw = v.to_string();
    let code = v["code"].as_u64().unwrap_or(0);
    if v.get("captcha_key").is_some() || raw.contains("captcha") {
        tr!("Discord が確認（CAPTCHA）を求めています。Riscord では表示できないため、QR コードでログインしてください。", "Discord is asking for verification (CAPTCHA). Riscord can't show it, so please log in with the QR code.", "Discord 要求验证（CAPTCHA）。Riscord 无法显示，请使用二维码登录。").into()
    } else if status == 429 {
        tr!(
            "試行回数が多すぎます。しばらく待ってからもう一度お試しください。",
            "Too many attempts. Wait a while and try again.",
            "尝试次数过多。请稍后再试。"
        )
        .into()
    } else if raw.contains("INVALID_LOGIN")
        || raw.contains("INVALID_PASSWORD")
        || raw.contains("PASSWORD_DOES_NOT_MATCH")
    {
        tr!(
            "メールアドレスまたはパスワードが違います。",
            "Incorrect email address or password.",
            "邮箱或密码错误。"
        )
        .into()
    } else if code == 60008 || raw.contains("INVALID_MFA") {
        tr!(
            "認証コードが違います。",
            "Incorrect authentication code.",
            "验证码错误。"
        )
        .into()
    } else if code == 60006 || raw.contains("ticket") {
        tr!(
            "時間が経ちすぎました。最初からログインし直してください。",
            "Too much time has passed. Please log in again from the start.",
            "时间过长。请从头重新登录。"
        )
        .into()
    } else if raw.contains("VERIFICATION") || raw.contains("NEW_LOGIN_LOCATION") || code == 70007 {
        tr!("新しい場所からのログインです。Discord から届いたメールで承認してから、もう一度ログインしてください。", "This is a login from a new location. Approve it from the email Discord sent you, then log in again.", "这是来自新位置的登录。请通过 Discord 发送的邮件批准后，再重新登录。").into()
    } else if code == 20013 || raw.contains("ACCOUNT_DISABLED") {
        tr!(
            "このアカウントは無効になっています。",
            "This account has been disabled.",
            "此账号已被停用。"
        )
        .into()
    } else {
        tr!(
            "ログインできませんでした（{status}）。QR コードでのログインも試してください。",
            "Couldn't log in ({status}). Try logging in with the QR code too.",
            "无法登录（{status}）。也请尝试用二维码登录。",
        )
    }
}

// ---- Fluxer ----

/// ハンドオフでのログインを始める（Fluxer の QR コードの代わり）。cancel を true にすると止まる
pub fn start_handoff(ctx: &Waker, instance: String) -> (Receiver<LoginEvent>, Arc<AtomicBool>) {
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    let rx = spawn(ctx, move |tx| async move {
        fluxer::handoff(&tx, &instance, &c).await
    });
    (rx, cancel)
}

mod fluxer {
    use super::*;
    use crate::service::Endpoints;

    /// 新しい場所からのログインの承認を待つ長さ（メールを開いて押すまで）
    const IP_AUTH_WAIT: Duration = Duration::from_secs(15 * 60);
    /// ハンドオフの状態を見に行く間隔
    const HANDOFF_POLL: Duration = Duration::from_secs(2);
    /// 確認（CAPTCHA）を解き直す回数
    const CAPTCHA_ATTEMPTS: usize = 3;

    /// 失敗の応答（状態と本文）
    pub(super) struct Failure {
        pub status: u16,
        pub body: Value,
    }

    async fn endpoints(instance: &str) -> std::result::Result<Endpoints, String> {
        crate::service::discover(instance).await.map_err(|e| {
            eprintln!("Fluxer の接続先を調べられませんでした: {}", error_summary(&e));
            tr!(
                "Fluxer のサーバー（{instance}）に接続できませんでした。名前と通信状態を確認してください。",
                "Couldn't reach the Fluxer server ({instance}). Check the name and your connection.",
                "无法连接到 Fluxer 服务器（{instance}）。请检查名称和网络连接。",
            )
        })
    }

    fn api(e: &Endpoints) -> String {
        crate::service::Service::Fluxer(e.clone()).api_base()
    }

    fn unreachable() -> String {
        tr!(
            "Fluxer に接続できませんでした。通信状態を確認してください。",
            "Couldn't connect to Fluxer. Check your connection.",
            "无法连接到 Fluxer。请检查网络连接。"
        )
        .into()
    }

    /// 1 回送る。2xx なら本文、それ以外は Failure
    async fn send(
        method: reqwest::Method,
        url: &str,
        body: Option<&Value>,
        captcha: Option<&str>,
    ) -> std::result::Result<std::result::Result<Value, Failure>, String> {
        let mut req = http().request(method, url);
        if let Some(b) = body {
            req = req.json(b);
        }
        if let Some(c) = captcha {
            req = req.header("X-Captcha-Token", c);
        }
        let r = req.send().await.map_err(|e| {
            eprintln!("Fluxer ログイン通信失敗: {}", reqwest_summary(&e));
            unreachable()
        })?;
        let status = r.status().as_u16();
        let v: Value = r.json().await.unwrap_or_default();
        if (200..300).contains(&status) {
            Ok(Ok(v))
        } else {
            // 本文には確認の値やチケットが入るので、ログには状態と code だけ出す
            eprintln!(
                "Fluxer ログイン失敗: {status} code={}",
                v["code"].as_str().unwrap_or("-")
            );
            Ok(Err(Failure { status, body: v }))
        }
    }

    /// 確認（ALTCHA）を求められたら解いて送り直す
    async fn post(
        url: &str,
        body: &Value,
    ) -> std::result::Result<std::result::Result<Value, Failure>, String> {
        let mut captcha: Option<String> = None;
        for _ in 0..CAPTCHA_ATTEMPTS {
            let r = send(reqwest::Method::POST, url, Some(body), captcha.as_deref()).await?;
            let Err(f) = &r else { return Ok(r) };
            let code = f.body["code"].as_str().unwrap_or("");
            if !matches!(code, "CAPTCHA_REQUIRED" | "INVALID_CAPTCHA")
                || f.body["captcha_provider"].as_str() != Some("altcha")
            {
                return Ok(r);
            }
            let challenge = f.body["altcha_challenge"].clone();
            // 計算に数秒かかることがあるので、通信のスレッドを止めないよう別のスレッドで解く
            let solved =
                tokio::task::spawn_blocking(move || crate::altcha::solve(&challenge, &|| false))
                    .await
                    .map_err(|_| unreachable())?;
            match solved {
                Ok(token) => captcha = Some(token),
                Err(e) => {
                    eprintln!("Fluxer の確認を解けませんでした: {e}");
                    return Err(tr!(
                        "Fluxer の確認（CAPTCHA）を通せませんでした。しばらく待ってからもう一度お試しください。",
                        "Couldn't pass Fluxer's verification (CAPTCHA). Wait a while and try again.",
                        "无法通过 Fluxer 的验证（CAPTCHA）。请稍后再试。"
                    )
                    .into());
                }
            }
        }
        Err(tr!(
            "Fluxer の確認（CAPTCHA）を通せませんでした。しばらく待ってからもう一度お試しください。",
            "Couldn't pass Fluxer's verification (CAPTCHA). Wait a while and try again.",
            "无法通过 Fluxer 的验证（CAPTCHA）。请稍后再试。"
        )
        .into())
    }

    fn token_event(v: &Value, e: &Endpoints) -> Option<LoginEvent> {
        v["token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .map(|t| LoginEvent::FluxerToken {
                token: t.to_string(),
                endpoints: e.clone(),
            })
    }

    pub async fn password(tx: &Tx, instance: &str, login: String, password: String) {
        let e = match endpoints(instance).await {
            Ok(e) => e,
            Err(m) => {
                tx.send(LoginEvent::Error(m));
                return;
            }
        };
        let body = json!({ "login": login, "password": password });
        let r = match post(&format!("{}/auth/login", api(&e)), &body).await {
            Ok(r) => r,
            Err(m) => {
                tx.send(LoginEvent::Error(m));
                return;
            }
        };
        let ev = match r {
            Ok(v) => {
                if let Some(t) = token_event(&v, &e) {
                    t
                } else if v["mfa"].as_bool() == Some(true) {
                    match v["ticket"].as_str() {
                        Some(ticket)
                            if v["totp"].as_bool() == Some(true)
                                || v["backup_codes"].as_bool() == Some(true) =>
                        {
                            LoginEvent::Mfa {
                                ticket: ticket.to_string(),
                            }
                        }
                        _ => LoginEvent::Error(tr!("このアカウントの二段階認証（セキュリティキー）には対応していません。ハンドオフでログインしてください。", "Two-factor authentication by security key isn't supported for this account. Please log in with a handoff code.", "不支持此账号的两步验证（安全密钥）。请使用交接码登录。").into()),
                    }
                } else {
                    LoginEvent::Error(error_text(200, &v))
                }
            }
            Err(f) if f.body["code"].as_str() == Some("IP_AUTHORIZATION_REQUIRED") => {
                match f.body["ticket"].as_str() {
                    Some(ticket) => wait_ip_authorization(tx, &e, ticket).await,
                    None => LoginEvent::Error(error_text(f.status, &f.body)),
                }
            }
            Err(f) => LoginEvent::Error(error_text(f.status, &f.body)),
        };
        tx.send(ev);
    }

    /// 新しい場所からのログイン: Fluxer から届くメールで承認されるまで待つ
    async fn wait_ip_authorization(tx: &Tx, e: &Endpoints, ticket: &str) -> LoginEvent {
        if !tx.send(LoginEvent::Notice(tr!(
            "新しい場所からのログインです。Fluxer から届いたメールのリンクで承認してください。承認されると自動でログインします。",
            "This is a login from a new location. Approve it with the link in the email Fluxer sent you. You'll be logged in automatically.",
            "这是来自新位置的登录。请通过 Fluxer 发送的邮件中的链接批准。批准后会自动登录。"
        ).into())) {
            return LoginEvent::Error(String::new());
        }
        let deadline = tokio::time::Instant::now() + IP_AUTH_WAIT;
        let url = format!(
            "{}/auth/ip-authorization/poll?ticket={}",
            api(e),
            urlencode(ticket)
        );
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(3)).await;
            match send(reqwest::Method::GET, &url, None, None).await {
                Ok(Ok(v)) if v["completed"].as_bool() == Some(true) => {
                    return token_event(&v, e).unwrap_or_else(|| {
                        LoginEvent::Error(tr!(
                            "承認されましたが、ログインできませんでした。もう一度ログインしてください。",
                            "It was approved, but logging in failed. Please log in again.",
                            "已批准，但登录失败。请重新登录。"
                        ).into())
                    });
                }
                Ok(Ok(_)) => {}
                Ok(Err(f)) if f.status == 429 => tokio::time::sleep(Duration::from_secs(10)).await,
                Ok(Err(f)) => return LoginEvent::Error(error_text(f.status, &f.body)),
                // 通信が一時的に切れても待ち続ける
                Err(_) => {}
            }
        }
        LoginEvent::Error(
            tr!(
                "承認を待つ時間が過ぎました。もう一度ログインしてください。",
                "Timed out waiting for approval. Please log in again.",
                "等待批准超时。请重新登录。"
            )
            .into(),
        )
    }

    pub async fn mfa(tx: &Tx, instance: &str, ticket: String, code: String) {
        let e = match endpoints(instance).await {
            Ok(e) => e,
            Err(m) => {
                tx.send(LoginEvent::Error(m));
                return;
            }
        };
        let body = json!({ "code": code, "ticket": ticket });
        let ev = match post(&format!("{}/auth/login/mfa/totp", api(&e)), &body).await {
            Ok(Ok(v)) => token_event(&v, &e).unwrap_or_else(|| {
                LoginEvent::Error(
                    tr!(
                        "ログインできませんでした。最初からやり直してください。",
                        "Couldn't log in. Please start over.",
                        "无法登录。请从头开始。"
                    )
                    .into(),
                )
            }),
            Ok(Err(f)) => LoginEvent::Error(error_text(f.status, &f.body)),
            Err(m) => LoginEvent::Error(m),
        };
        tx.send(ev);
    }

    pub async fn handoff(tx: &Tx, instance: &str, cancel: &AtomicBool) {
        let ended = |m: String| LoginEvent::QrEnded(m);
        let e = match endpoints(instance).await {
            Ok(e) => e,
            Err(m) => {
                tx.send(ended(m));
                return;
            }
        };
        let base = api(&e);
        // return_uri を付けないと「コードを見比べる」方式になる（公式アプリへのディープリンクを使わない）
        let started = match send(
            reqwest::Method::POST,
            &format!("{base}/auth/handoff/initiate"),
            Some(&json!({})),
            None,
        )
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(f)) => {
                tx.send(ended(error_text(f.status, &f.body)));
                return;
            }
            Err(m) => {
                tx.send(ended(m));
                return;
            }
        };
        let (Some(code), Some(secret)) = (
            started["code"].as_str().filter(|c| is_handoff_code(c)),
            started["poll_secret"].as_str(),
        ) else {
            tx.send(ended(
                tr!(
                    "ハンドオフのコードを用意できませんでした。作り直してください。",
                    "Couldn't prepare a handoff code. Please regenerate it.",
                    "无法准备交接码。请重新生成。"
                )
                .into(),
            ));
            return;
        };
        if !tx.send(LoginEvent::HandoffCode {
            code: code.to_string(),
            browser: e.browser_login_url(code),
            sso: e.sso.clone(),
        }) {
            return;
        }
        let status_url = format!("{base}/auth/handoff/{code}/status");
        let body = json!({ "poll_secret": secret });
        loop {
            // 待っている間も取り消しに気づけるよう、短く区切って眠る
            for _ in 0..(HANDOFF_POLL.as_millis() / 250) {
                if cancel.load(Relaxed) {
                    // 画面を離れた: サーバー側のコードも取り消しておく
                    let _ = send(
                        reqwest::Method::DELETE,
                        &format!("{base}/auth/handoff/{code}"),
                        Some(&body),
                        None,
                    )
                    .await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            match send(reqwest::Method::POST, &status_url, Some(&body), None).await {
                Ok(Ok(v)) => match v["status"].as_str().unwrap_or("") {
                    "completed" => {
                        tx.send(token_event(&v, &e).unwrap_or_else(|| {
                            ended(tr!(
                                "承認されましたが、ログインできませんでした。作り直してください。",
                                "It was approved, but logging in failed. Please regenerate the code.",
                                "已批准，但登录失败。请重新生成交接码。"
                            ).into())
                        }));
                        return;
                    }
                    "denied" => {
                        tx.send(ended(tr!(
                            "ログインが拒否されました。もう一度試すにはコードを作り直してください。",
                            "The login was denied. Regenerate the code to try again.",
                            "登录被拒绝。要重试，请重新生成交接码。"
                        ).into()));
                        return;
                    }
                    "expired" => {
                        tx.send(ended(
                            tr!(
                                "コードの期限が切れました。作り直してください。",
                                "The code has expired. Please regenerate it.",
                                "交接码已过期。请重新生成。"
                            )
                            .into(),
                        ));
                        return;
                    }
                    _ => {}
                },
                Ok(Err(f)) if f.status == 429 => tokio::time::sleep(Duration::from_secs(5)).await,
                Ok(Err(f)) => {
                    tx.send(ended(error_text(f.status, &f.body)));
                    return;
                }
                // 通信が一時的に切れても待ち続ける
                Err(_) => {}
            }
        }
    }

    /// サーバーから届いたコードを URL に入れてよいか（英数字と、区切りの -。例: S5A6T7-HHGPQT）
    fn is_handoff_code(c: &str) -> bool {
        !c.is_empty()
            && c.len() <= 64
            && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !c.starts_with('-')
    }

    fn urlencode(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    /// Fluxer のログインの失敗を利用者向けの言葉にする（code は文字列）
    pub fn error_text(status: u16, v: &Value) -> String {
        let code = v["code"].as_str().unwrap_or("");
        match code {
            "INVALID_EMAIL_OR_PASSWORD" | "INVALID_LOGIN_OR_PASSWORD" => tr!(
                "メールアドレスまたはパスワードが違います。",
                "Incorrect email address or password.",
                "邮箱或密码错误。"
            )
            .into(),
            "INVALID_CODE" => tr!("認証コードが違います。", "Incorrect authentication code.", "验证码错误。").into(),
            "SESSION_TIMEOUT" | "HANDOFF_CODE_EXPIRED" => tr!(
                "時間が経ちすぎました。最初からログインし直してください。",
                "Too much time has passed. Please log in again from the start.",
                "时间过长。请从头重新登录。"
            )
            .into(),
            "RATE_LIMITED" | "HANDOFF_ATTEMPTS_EXCEEDED" => tr!(
                "試行回数が多すぎます。しばらく待ってからもう一度お試しください。",
                "Too many attempts. Wait a while and try again.",
                "尝试次数过多。请稍后再试。"
            )
            .into(),
            "SSO_REQUIRED" => tr!(
                "このサーバーはシングルサインオン（SSO）でのログインが必要です。右の「ブラウザでログイン」から入ってください。",
                "This server requires single sign-on (SSO). Use \"Log in in the browser\" on the right.",
                "此服务器要求单点登录（SSO）。请使用右侧的「在浏览器中登录」。"
            )
            .into(),
            "ACCOUNT_DISABLED" | "ACCESS_DENIED" => tr!(
                "このアカウントではログインできません（無効になっているか、制限されています）。",
                "This account can't log in (it is disabled or restricted).",
                "此账号无法登录（已停用或受限）。"
            )
            .into(),
            "CAPTCHA_REQUIRED" | "INVALID_CAPTCHA" => tr!(
                "Fluxer の確認（CAPTCHA）を通せませんでした。しばらく待ってからもう一度お試しください。",
                "Couldn't pass Fluxer's verification (CAPTCHA). Wait a while and try again.",
                "无法通过 Fluxer 的验证（CAPTCHA）。请稍后再试。"
            )
            .into(),
            _ if status == 429 => tr!(
                "試行回数が多すぎます。しばらく待ってからもう一度お試しください。",
                "Too many attempts. Wait a while and try again.",
                "尝试次数过多。请稍后再试。"
            )
            .into(),
            _ => tr!(
                "Fluxer にログインできませんでした（{status}）。ハンドオフでのログインも試してください。",
                "Couldn't log in to Fluxer ({status}). Try logging in with a handoff code too.",
                "无法登录 Fluxer（{status}）。也请尝试用交接码登录。",
            ),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn fluxer_errors_are_explained() {
            assert!(
                error_text(400, &json!({"code": "INVALID_EMAIL_OR_PASSWORD"})).contains("違います")
            );
            assert!(error_text(400, &json!({"code": "INVALID_CODE"})).contains("認証コード"));
            assert!(error_text(429, &json!({"code": "RATE_LIMITED"})).contains("多すぎます"));
            assert!(error_text(403, &json!({"code": "SSO_REQUIRED"})).contains("SSO"));
            assert!(error_text(500, &json!({})).contains("500"));
        }

        #[test]
        fn handoff_codes_and_tickets_are_url_safe() {
            assert!(is_handoff_code("ABCDEF123456"));
            assert!(is_handoff_code("S5A6T7-HHGPQT"));
            assert!(!is_handoff_code("-x"));
            assert!(!is_handoff_code("../x"));
            assert!(!is_handoff_code(""));
            assert_eq!(urlencode("a b/c+"), "a%20b%2Fc%2B");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_errors_are_explained() {
        assert!(
            login_error_text(400, &json!({ "captcha_key": ["captcha-required"] }))
                .contains("QR コード")
        );
        assert!(login_error_text(400, &json!({ "code": 50035, "errors": { "login": { "_errors": [{ "code": "INVALID_LOGIN" }] } } })).contains("違います"));
        assert!(login_error_text(400, &json!({ "code": 60008 })).contains("認証コード"));
        assert!(login_error_text(429, &json!({ "retry_after": 3 })).contains("多すぎます"));
        assert!(login_error_text(500, &json!({})).contains("500"));
    }

    #[test]
    fn qr_url_becomes_modules() {
        let (w, cells) =
            qr_modules("https://discord.com/ra/abcdefghijklmnopqrstuvwxyz0123456789").unwrap();
        assert_eq!(cells.len(), w * w);
        assert!(w >= 21 && cells.iter().any(|&c| c) && cells.iter().any(|&c| !c));
    }

    #[test]
    fn rsa_round_trip_matches_remote_auth() {
        // サーバーと同じ手順（公開鍵で暗号化 → 秘密鍵で復号）が通ること
        let key = RsaPrivateKey::new(&mut rand::rngs::OsRng, 1024).unwrap();
        let enc = key
            .to_public_key()
            .encrypt(&mut rand::rngs::OsRng, Oaep::new::<Sha256>(), b"nonce")
            .unwrap();
        assert_eq!(key.decrypt(Oaep::new::<Sha256>(), &enc).unwrap(), b"nonce");
        assert!(key.to_public_key().to_public_key_der().is_ok());
        let proof = URL_SAFE_NO_PAD.encode(Sha256::digest(b"nonce"));
        assert!(!proof.contains('=') && !proof.contains('+'));
    }
}
