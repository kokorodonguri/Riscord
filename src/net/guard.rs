//! Discord が CAPTCHA・アカウントの確認・接続の遮断を返したら、しばらく送るのをやめる。
//! デスクトップ版と riscord-core（Android）で共有する。
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Method;
use serde_json::Value;
use tokio::time::Instant;

/// CAPTCHA・アカウントの確認を求められたときに止める長さ
const CHALLENGE_PAUSE: Duration = Duration::from_secs(30 * 60);
/// Cloudflare に遮断されたときに止める長さ
const BLOCKED_PAUSE: Duration = Duration::from_secs(10 * 60);
/// 「アカウントの確認が必要」のエラーコード
const VERIFY_ACCOUNT: [u64; 2] = [40002, 50178];
/// 「DM を開くのが速すぎる」「メッセージの送信を一時的に止めている」のエラーコード
const LIMITED: [u64; 2] = [40003, 40004];
/// 「Cloudflare が遮断している」のエラーコード
const CLOUDFLARE_BLOCK: u64 = 40333;

/// まとめて止める操作の種類
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Send,
    Join,
    Friend,
    NewDm,
    /// 利用者が頼んでいないのに送るもの（既読・入力中）。ほかの操作が止められている間も送らない
    Auto,
    /// それ以外は、同じ操作（メソッドと ID を伏せたパス）だけを止める。
    /// ひとまとめにすると、プロフィール変更の CAPTCHA で履歴の読み込みまで止まるため
    Other(String),
}

pub fn classify(method: &Method, path: &str, body: Option<&Value>) -> Kind {
    let p = path.split('?').next().unwrap_or(path);
    let segs: Vec<&str> = p.trim_start_matches('/').split('/').collect();
    match (method.as_str(), segs.as_slice()) {
        ("POST", ["channels", _, "messages"]) => Kind::Send,
        ("POST", ["channels", _, "typing"] | ["channels", _, "messages", _, "ack"]) => Kind::Auto,
        ("POST", ["invites", _]) => Kind::Join,
        ("POST", ["users", "@me", "channels"]) => Kind::NewDm,
        ("POST", ["users", "@me", "relationships"]) => Kind::Friend,
        // type 2 はブロック。身を守る操作なので、申請と一緒には止めない
        ("PUT", ["users", "@me", "relationships", _])
            if body.is_none_or(|b| b["type"].as_u64() != Some(2)) =>
        {
            Kind::Friend
        }
        ("PUT", ["users", "@me", "relationships", _]) => Kind::Other("block".into()),
        _ => Kind::Other(format!("{method} {}", mask_path(path))),
    }
}

/// ID・招待コード・絵文字・検索語などを伏せたパス。決まった語だけを残す
pub fn mask_path(path: &str) -> String {
    let p = path.split(['?', '#']).next().unwrap_or("");
    let mut out = String::new();
    let mut prev = "";
    for seg in p.split('/').filter(|s| !s.is_empty()) {
        let word = seg == "@me"
            || seg
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'-' || b == b'_');
        // 英小文字だけのコードや名前もありうる場所は、必ず伏せる
        let secret = matches!(
            prev,
            "invites" | "reactions" | "webhooks" | "templates" | "channels" | "guilds"
        );
        out.push('/');
        out.push_str(if word && !secret { seg } else { ":id" });
        prev = seg;
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Captcha,
    VerifyAccount,
    /// この操作を Discord が一時的に制限した
    Limited,
    Blocked,
    /// 断られる応答が短い間に続いた
    Errors,
}

/// 送るのを止めている（anyhow のエラーとしても返す）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Paused {
    pub reason: Reason,
    pub remaining: Duration,
}

impl std::fmt::Display for Paused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let min = self.remaining.as_secs().div_ceil(60).max(1);
        let text: String = match self.reason {
            Reason::Captcha => tr!(
                "Discord が確認（CAPTCHA）を求めたため、この操作を止めています（あと約 {min} 分）。公式アプリで確認してください",
                "Discord asked for verification (CAPTCHA), so this action is paused (about {min} min left). Please check the official app",
                "Discord 要求验证（CAPTCHA），因此已暂停此操作（约剩 {min} 分钟）。请在官方应用中确认",
            ),
            Reason::VerifyAccount => tr!(
                "Discord がアカウントの確認を求めたため、送信や変更を止めています（あと約 {min} 分）。公式アプリで確認してください",
                "Discord asked you to verify your account, so sending and changes are paused (about {min} min left). Please check the official app",
                "Discord 要求验证账号，因此已暂停发送和更改（约剩 {min} 分钟）。请在官方应用中确认",
            ),
            Reason::Limited => tr!(
                "Discord がこの操作を一時的に制限したため、止めています（あと約 {min} 分）。公式アプリで状態を確認してください",
                "Discord temporarily limited this action, so it is paused (about {min} min left). Please check the official app",
                "Discord 暂时限制了此操作，因此已暂停（约剩 {min} 分钟）。请在官方应用中查看状态",
            ),
            Reason::Blocked => tr!(
                "Discord への接続が一時的に制限されたため、通信を止めています（あと約 {min} 分）",
                "Access to Discord is temporarily blocked, so requests are paused (about {min} min left)",
                "与 Discord 的连接暂时受到限制，因此已暂停通信（约剩 {min} 分钟）",
            ),
            Reason::Errors => tr!(
                "Discord に断られる通信が続いたため、通信を止めています（あと約 {min} 分）",
                "Discord kept rejecting requests, so requests are paused (about {min} min left)",
                "Discord 连续拒绝请求，因此已暂停通信（约剩 {min} 分钟）",
            ),
        };
        f.write_str(&text)
    }
}
impl std::error::Error for Paused {}

#[derive(Default)]
struct Pauses {
    kinds: HashMap<Kind, (Instant, Reason)>,
    writes: Option<Instant>,
    errors: Option<Instant>,
}

/// 接続（IP）ごとの遮断。同じプロセスの全アカウントで共有する
pub type Block = Arc<Mutex<Option<Instant>>>;

/// 1 アカウント分の停止の状態
#[derive(Default)]
pub struct Guard {
    pauses: Mutex<Pauses>,
    block: Block,
}

fn left(until: Option<Instant>, reason: Reason, now: Instant) -> Option<Paused> {
    let remaining = until?.checked_duration_since(now)?;
    (!remaining.is_zero()).then_some(Paused { reason, remaining })
}

/// 操作ごとの停止のうち、一番長く続くもの
fn kinds_left(p: &Pauses, now: Instant) -> Option<Paused> {
    let (until, reason) = p.kinds.values().max_by_key(|(until, _)| *until)?;
    left(Some(*until), *reason, now)
}

impl Guard {
    pub fn sharing(block: Block) -> Self {
        Self {
            block,
            ..Default::default()
        }
    }

    /// 断られる応答が続いたので、しばらく全部止める
    pub fn pause_for_errors(&self) -> Paused {
        let until = Instant::now() + BLOCKED_PAUSE;
        self.pauses.lock().unwrap_or_else(|e| e.into_inner()).errors = Some(until);
        Paused {
            reason: Reason::Errors,
            remaining: BLOCKED_PAUSE,
        }
    }

    /// 今止めているもの（同じ理由は 1 つにまとめる）
    pub fn active(&self) -> Vec<Paused> {
        let now = Instant::now();
        let block = *self.block.lock().unwrap_or_else(|e| e.into_inner());
        let p = self.pauses.lock().unwrap_or_else(|e| e.into_inner());
        [
            left(block, Reason::Blocked, now),
            left(p.errors, Reason::Errors, now),
            left(p.writes, Reason::VerifyAccount, now),
            kinds_left(&p, now),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// 今は送ってはいけないなら、その理由
    pub fn check(&self, method: &Method, kind: &Kind) -> Option<Paused> {
        self.check_at(method, kind, Instant::now())
    }

    fn check_at(&self, method: &Method, kind: &Kind, now: Instant) -> Option<Paused> {
        let block = *self.block.lock().unwrap_or_else(|e| e.into_inner());
        let p = self.pauses.lock().unwrap_or_else(|e| e.into_inner());
        left(block, Reason::Blocked, now)
            .or_else(|| left(p.errors, Reason::Errors, now))
            .or_else(|| {
                left(
                    p.writes.filter(|_| *method != Method::GET),
                    Reason::VerifyAccount,
                    now,
                )
            })
            .or_else(|| match kind {
                Kind::Auto => kinds_left(&p, now),
                _ => {
                    let (until, reason) = p.kinds.get(kind)?;
                    left(Some(*until), *reason, now)
                }
            })
    }

    /// 失敗の応答を見て、必要なら止める。
    /// 返り値の bool は、今止め始めたか（同じ停止の間に届いた残りの応答では false）
    /// wait は 429 の Retry-After（遮断が決まった長さより長く続くなら、それに従う）
    pub fn observe(
        &self,
        kind: &Kind,
        status: u16,
        body: &str,
        wait: Option<Duration>,
    ) -> Option<(Paused, bool)> {
        self.observe_at(kind, status, body, wait, Instant::now())
    }

    fn observe_at(
        &self,
        kind: &Kind,
        status: u16,
        body: &str,
        wait: Option<Duration>,
        now: Instant,
    ) -> Option<(Paused, bool)> {
        let code = |v: &Value| v["code"].as_u64();
        let v = serde_json::from_str::<Value>(body).ok();
        let (reason, pause) = match &v {
            Some(v) if v.get("captcha_key").is_some() || v.get("captcha_sitekey").is_some() => {
                (Reason::Captcha, CHALLENGE_PAUSE)
            }
            Some(v) if code(v).is_some_and(|c| VERIFY_ACCOUNT.contains(&c)) => {
                (Reason::VerifyAccount, CHALLENGE_PAUSE)
            }
            Some(v) if code(v).is_some_and(|c| LIMITED.contains(&c)) => {
                (Reason::Limited, CHALLENGE_PAUSE)
            }
            Some(v) if code(v) == Some(CLOUDFLARE_BLOCK) => (Reason::Blocked, BLOCKED_PAUSE),
            // 本文が JSON でない 429 は Discord ではなく Cloudflare の遮断
            None if status == 429 => (Reason::Blocked, BLOCKED_PAUSE),
            _ => return None,
        };
        let mut block = self.block.lock().unwrap_or_else(|e| e.into_inner());
        let mut p = self.pauses.lock().unwrap_or_else(|e| e.into_inner());
        p.kinds.retain(|_, (until, _)| *until > now);
        let old = match reason {
            Reason::Blocked | Reason::Errors => *block,
            Reason::VerifyAccount => p.writes,
            Reason::Captcha | Reason::Limited => p.kinds.get(kind).map(|(until, _)| *until),
        }
        .filter(|until| *until > now);
        let mut until = old.unwrap_or(now + pause);
        if let Some(wait) = wait {
            until = until.max(now + wait);
        }
        match reason {
            Reason::Blocked | Reason::Errors => *block = Some(until),
            Reason::VerifyAccount => p.writes = Some(until),
            Reason::Captcha | Reason::Limited => {
                p.kinds.insert(kind.clone(), (until, reason));
            }
        }
        let remaining = until.duration_since(now);
        Some((Paused { reason, remaining }, old.is_none()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn actions_are_classified() {
        let c = |m: Method, p: &str| classify(&m, p, None);
        assert_eq!(c(Method::POST, "/channels/1/messages"), Kind::Send);
        assert_eq!(c(Method::POST, "/invites/abc"), Kind::Join);
        assert_eq!(c(Method::POST, "/users/@me/channels"), Kind::NewDm);
        assert_eq!(c(Method::POST, "/users/@me/relationships"), Kind::Friend);
        assert_eq!(c(Method::PUT, "/users/@me/relationships/1"), Kind::Friend);
        assert_eq!(c(Method::POST, "/channels/1/messages/2/ack"), Kind::Auto);
        assert_eq!(c(Method::POST, "/channels/1/typing"), Kind::Auto);
        for (m, p) in [
            (Method::GET, "/channels/1/messages?limit=50"),
            (Method::GET, "/invites/abc"),
            (Method::GET, "/users/@me/channels"),
        ] {
            assert!(matches!(c(m, p), Kind::Other(_)), "{p}");
        }
        let block = classify(
            &Method::PUT,
            "/users/@me/relationships/1",
            Some(&json!({"type": 2})),
        );
        assert_ne!(block, Kind::Friend);
    }

    #[test]
    fn masked_paths_keep_no_identifiers() {
        for (path, masked) in [
            (
                "/channels/123/messages/456/ack",
                "/channels/:id/messages/:id/ack",
            ),
            ("/invites/abcdef?with_counts=true", "/invites/:id"),
            (
                "/guilds/1/messages/search?content=secret",
                "/guilds/:id/messages/search",
            ),
            (
                "/channels/1/messages/2/reactions/kusa%3A7/@me",
                "/channels/:id/messages/:id/reactions/:id/@me",
            ),
            ("/webhooks/1/AbC-tok3n", "/webhooks/:id/:id"),
            (
                "/users/@me/settings-proto/1",
                "/users/@me/settings-proto/:id",
            ),
        ] {
            assert_eq!(mask_path(path), masked);
        }
    }

    #[test]
    fn captcha_pauses_only_the_same_kind_and_expires() {
        let g = Guard::default();
        let now = Instant::now();
        let body = r#"{"captcha_key":["captcha-required"],"captcha_rqtoken":"secret"}"#;
        let (p, new) = g.observe_at(&Kind::Join, 400, body, None, now).unwrap();
        assert!(new);
        assert_eq!(p.reason, Reason::Captcha);
        assert!(!p.to_string().contains("secret"));
        assert!(g.check_at(&Method::POST, &Kind::Join, now).is_some());
        assert!(g.check_at(&Method::POST, &Kind::Send, now).is_none());
        // 同じ停止の間の応答では、知らせ直さず延ばしもしない
        let later = now + Duration::from_secs(60);
        let (p, new) = g.observe_at(&Kind::Join, 400, body, None, later).unwrap();
        assert!(!new);
        assert_eq!(p.remaining, CHALLENGE_PAUSE - Duration::from_secs(60));
        assert!(g
            .check_at(&Method::POST, &Kind::Join, now + CHALLENGE_PAUSE)
            .is_none());
        assert!(Guard::default()
            .check_at(&Method::POST, &Kind::Join, now)
            .is_none());
    }

    #[test]
    fn verification_pauses_writes_and_a_block_pauses_everything() {
        let now = Instant::now();
        let read = classify(&Method::GET, "/channels/1/messages", None);
        let g = Guard::default();
        g.observe_at(&Kind::Send, 403, r#"{"code":40002}"#, None, now);
        assert!(g.check_at(&Method::POST, &Kind::Join, now).is_some());
        assert!(g.check_at(&Method::GET, &read, now).is_none());

        let g = Guard::default();
        g.observe_at(&read, 429, "<html>", None, now);
        assert!(g.check_at(&Method::GET, &read, now).is_some());
        assert!(g
            .check_at(&Method::GET, &read, now + BLOCKED_PAUSE)
            .is_none());
    }

    #[test]
    fn ordinary_errors_do_not_pause() {
        let g = Guard::default();
        for (status, body) in [
            (429, r#"{"retry_after":1.0,"global":false}"#),
            (403, r#"{"code":50013,"message":"Missing Permissions"}"#),
            (502, "<html>bad gateway</html>"),
        ] {
            assert!(g.observe(&Kind::Send, status, body, None).is_none());
        }
        assert!(g.check(&Method::POST, &Kind::Send).is_none());
    }
}
