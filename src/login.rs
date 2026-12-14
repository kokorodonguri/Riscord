//! トークンを手で貼らずにログインする方法。
//! - QR コード: 公式デスクトップ版と同じ Remote Auth。スマホの Discord アプリで読み取って承認する（パスワードを扱わない）
//! - メールアドレスとパスワード: /auth/login。二段階認証（認証アプリのコード）にも対応する
//!
//! どちらも最後に受け取るのは今までと同じユーザートークンで、それを LoginEvent::Token で渡す。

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
pub const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) riscord/0.1";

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

pub fn password(ctx: &Waker, login: String, password: String) -> Receiver<LoginEvent> {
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
pub fn mfa(ctx: &Waker, ticket: String, code: String) -> Receiver<LoginEvent> {
    spawn(ctx, move |tx| async move {
        let code: String = code
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .collect();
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
    let v: Value = r.json().await.unwrap_or_default();
    if (200..300).contains(&status) {
        return Ok(v);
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
