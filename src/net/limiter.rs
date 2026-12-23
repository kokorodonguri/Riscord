//! REST の送信を 1 アカウントにつき 1 か所で管理する。デスクトップ版と riscord-core（Android）で共有する。
//!
//! Discord の決まり（https://discord.com/developers/docs/topics/rate-limits）に従って、
//! - バケット（X-RateLimit-Bucket と主要な ID の組）ごとの残り回数と、全体の上限を守る
//! - Retry-After の間は、つなぎ直しても何も送らない
//! - 401 のあとは送るのをやめる。断られた操作（403 など）は送り直さない
//! - 結果が分からない書き込みは送り直さない
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use reqwest::{header::HeaderMap, Method};
use serde_json::Value;
use tokio::time::Instant;

use super::guard::{self, Guard, Paused};
use crate::gateway::paced;

/// 同時に送る数（普通のリクエスト・添付の送信）
const CONCURRENT: usize = 8;
const UPLOADS: usize = 2;
/// 送る順番を待てる数。超えたら溜めずに失敗にする
const MAX_QUEUE: usize = 100;
/// 1 秒あたりの上限。Discord の上限は 50 なので、少し余らせる
const PER_SECOND: usize = 40;
/// 429 のあとに送り直す回数（429 は処理されていないので、書き込みでも二重にならない）
const RETRIES: usize = 2;
/// Retry-After が読めないときに待つ長さと、信じる長さの上限
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(60);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
/// 401・403・429 がこの間にこれだけ続いたら、異常とみなして止める
/// （Discord は 10 分に 10,000 回で IP ごと遮断する。普通に使っていれば届かない数にしてある）
const INVALID_WINDOW: Duration = Duration::from_secs(10 * 60);
const INVALID_LIMIT: usize = 100;
/// identify の間隔と、1 時間あたりの上限（Discord は 1 日 1000 回でトークンを無効にする）
const IDENTIFY_INTERVAL: Duration = Duration::from_secs(5);
const IDENTIFY_WINDOW: Duration = Duration::from_secs(60 * 60);
const IDENTIFY_LIMIT: usize = 30;
/// 送り始めてからこの時間までの GET には相乗りする（それより古いと、中身が古いかもしれない）
const JOIN_WINDOW: Duration = Duration::from_secs(1);

/// 「低速モード中」のエラーコード
const SLOW_MODE: u64 = 20016;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 401 以外の失敗。表示は「GET /path: 403 Forbidden (50013 Missing Permissions)」。
/// 本文には CAPTCHA のトークンなどが入ることがあるので、表示（ログ）には code と message だけを出す
#[derive(Clone)]
pub struct HttpError {
    pub status: u16,
    /// 「GET /path: 403 Forbidden」
    pub head: String,
    /// 返ってきた本文そのまま（理由の判定に使う。ログには出さない）
    pub body: String,
}
impl HttpError {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_default()
    }
}
impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.head)?;
        let v = self.json();
        let code = v["code"].as_u64();
        let message: String = v["message"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        match (code, message.is_empty()) {
            (Some(code), false) => write!(f, " ({code} {message})"),
            (Some(code), true) => write!(f, " ({code})"),
            (None, false) => write!(f, " ({message})"),
            (None, true) => Ok(()),
        }
    }
}
impl std::fmt::Debug for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl std::error::Error for HttpError {}

/// 送れなかった・断られた理由
#[derive(Clone, Debug)]
pub enum ApiError {
    /// CAPTCHA などで止めている（送っていない）
    Paused(Paused),
    /// トークンが無効（送っていないか、断られた）
    Unauthorized,
    /// レート制限の間なので送っていないか、429 で断られた
    RateLimited(Duration),
    /// 待っている数が多すぎる・順番が来なかった（送っていない）
    Busy,
    Http(HttpError),
    /// 通信の失敗。maybe_sent なら、Discord に届いているかもしれない
    Network {
        maybe_sent: bool,
        text: String,
    },
}
impl ApiError {
    /// Discord で処理されていないと言い切れるか
    pub fn not_processed(&self) -> bool {
        match self {
            ApiError::Http(e) => (400..500).contains(&e.status),
            ApiError::Network { maybe_sent, .. } => !maybe_sent,
            _ => true,
        }
    }
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Paused(p) => p.fmt(f),
            ApiError::Unauthorized => f.write_str(tr!(
                "トークンが無効です (401)",
                "Invalid token (401)",
                "令牌无效 (401)"
            )),
            ApiError::RateLimited(wait) => {
                let secs = wait.as_secs_f64().ceil() as u64;
                f.write_str(&tr!(
                    "Discord のレート制限中です。{secs} 秒ほど待ってから試してください",
                    "Rate limited by Discord. Try again in about {secs} seconds",
                    "正受到 Discord 的速率限制。请约 {secs} 秒后再试",
                ))
            }
            ApiError::Busy => f.write_str(tr!(
                "通信が混み合っているため送りませんでした。しばらく待ってから試してください",
                "Too many requests are waiting, so this wasn't sent. Try again in a moment",
                "等待中的请求过多，因此未发送。请稍后再试"
            )),
            ApiError::Http(e) => e.fmt(f),
            ApiError::Network { text, .. } => f.write_str(text),
        }
    }
}
impl std::error::Error for ApiError {}

/// 通信の結果を受け取る側（記録・画面への知らせ）
pub trait Hooks: Send + Sync {
    fn log(&self, _method: &Method, _path: &str, _result: &str) {}
    /// 送るのを止め始めた
    fn paused(&self, _paused: &Paused) {}
    /// トークンが無効だと確かめた
    fn unauthorized(&self) {}
}

/// 1 回の送信
pub struct Call<'a> {
    pub http: &'a reqwest::Client,
    pub base: &'a str,
    pub token: &'a str,
    /// Discord か（Fluxer の応答は CAPTCHA などの判定に使わない）
    pub discord: bool,
    pub method: Method,
    pub path: &'a str,
    /// 操作の種類を見分けるためだけに使う（送るのは build が付けたもの）
    pub body: Option<&'a Value>,
    /// 添付付き。時間がかかるので、普通のリクエストとは別の枠で数える
    pub upload: bool,
    /// レート制限と順番待ちに使ってよい時間の合計
    pub max_wait: Duration,
}

/// バケットを引くための、ID を伏せたパスと主要な ID
struct Route {
    template: String,
    major: String,
}
impl Route {
    fn new(method: &Method, path: &str) -> Self {
        let p = path.split('?').next().unwrap_or(path);
        let segs: Vec<&str> = p.trim_start_matches('/').split('/').collect();
        let major = match segs.as_slice() {
            ["webhooks", id, token, ..] => format!("webhooks/{id}/{token}"),
            [root @ ("channels" | "guilds" | "webhooks"), id, ..] => format!("{root}/{id}"),
            _ => String::new(),
        };
        Self {
            template: format!("{method} {}", guard::mask_path(path)),
            major,
        }
    }
}

#[derive(Default)]
struct Bucket {
    /// 応答を 1 度でも受けたか。受けるまでは残り回数が分からないので 1 件ずつ送る
    seen: bool,
    limit: Option<u32>,
    remaining: Option<u32>,
    reset_at: Option<Instant>,
    /// 429 の Retry-After が明ける時刻
    blocked_until: Option<Instant>,
    in_flight: u32,
    /// in_flight のうち添付の送信。長くかかるので、ほかの送信を待たせる数には入れない
    uploading: u32,
}
impl Bucket {
    fn begin(&mut self, upload: bool) {
        self.in_flight += 1;
        self.uploading += u32::from(upload);
    }
    fn end(&mut self, upload: bool) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.uploading = self.uploading.saturating_sub(u32::from(upload));
    }
    /// 今送ってよければ None
    fn wait(&mut self, now: Instant) -> Option<Wait> {
        if let Some(until) = self.blocked_until.filter(|t| *t > now) {
            return Some(Wait::Until(until));
        }
        if self.reset_at.is_some_and(|t| t <= now) {
            self.remaining = self.limit;
            self.reset_at = None;
        }
        match (self.remaining, self.reset_at) {
            (Some(0), Some(reset)) => Some(Wait::Until(reset)),
            (Some(0), None) if self.in_flight > 0 => Some(Wait::Change),
            _ if !self.seen && self.in_flight > self.uploading => Some(Wait::Change),
            _ => None,
        }
    }
    fn idle(&self, now: Instant) -> bool {
        self.in_flight == 0
            && self.blocked_until.is_none_or(|t| t <= now)
            && self.reset_at.is_none_or(|t| t <= now)
    }
}

enum Wait {
    Until(Instant),
    /// ほかの応答が届くまで
    Change,
}

#[derive(Default)]
struct State {
    /// ID を伏せたパス → X-RateLimit-Bucket
    hashes: HashMap<String, String>,
    buckets: HashMap<String, Arc<Mutex<Bucket>>>,
    global_until: Option<Instant>,
    /// 直近 1 秒に送った時刻
    recent: VecDeque<Instant>,
    /// 順番待ち（番号と、同じ順番に並べる相手を決めるパス）
    waiting: Vec<(u64, String)>,
    active: usize,
    uploads: usize,
    unauthorized: bool,
    /// 401 を受け、トークンが本当に無効かを確かめている（終わるまでほかの送信は待つ）
    confirming: bool,
    invalid: VecDeque<Instant>,
    identifies: VecDeque<Instant>,
}
impl State {
    fn bucket(&mut self, route: &Route, now: Instant) -> Arc<Mutex<Bucket>> {
        let id = self.hashes.get(&route.template).unwrap_or(&route.template);
        let key = format!("{id} {}", route.major);
        if self.buckets.len() >= 512 && !self.buckets.contains_key(&key) {
            self.buckets.retain(|_, b| !lock(b).idle(now));
        }
        self.buckets.entry(key).or_default().clone()
    }
}

type Shared = tokio::sync::watch::Receiver<Option<Result<Arc<[u8]>, ApiError>>>;
/// 送っている途中の GET
struct Flight {
    id: u64,
    sent_at: Option<Instant>,
    result: Shared,
}

/// 1 アカウント分の送信の状態。つなぎ直しても同じものを使う
pub struct Account {
    pub guard: Guard,
    pub stats: Stats,
    /// Gateway の接続は 1 本だけ
    pub gateway: Arc<tokio::sync::Semaphore>,
    state: Mutex<State>,
    flights: Mutex<HashMap<String, Flight>>,
    changed: tokio::sync::Notify,
    seq: AtomicU64,
}
impl Default for Account {
    fn default() -> Self {
        Self {
            guard: Guard::default(),
            stats: Stats::default(),
            gateway: Arc::new(tokio::sync::Semaphore::new(1)),
            state: Default::default(),
            flights: Default::default(),
            changed: Default::default(),
            seq: Default::default(),
        }
    }
}

/// トークンごとの状態。つなぎ直しても同じものを返すので、再接続では待ちや停止が解けない
/// （アプリを起動し直すと解ける）。トークンそのものは持たない
pub fn for_token(token: &str) -> Arc<Account> {
    use std::hash::{BuildHasher, RandomState};
    type Accounts = Mutex<HashMap<u64, Arc<Account>>>;
    static ALL: OnceLock<(RandomState, Accounts, guard::Block)> = OnceLock::new();
    let (hasher, all, block) = ALL.get_or_init(Default::default);
    lock(all)
        .entry(hasher.hash_one(token))
        .or_insert_with(|| {
            // Cloudflare の遮断は IP ごとなので、どのアカウントでも止める
            Arc::new(Account {
                guard: Guard::sharing(block.clone()),
                ..Default::default()
            })
        })
        .clone()
}

/// 順番待ちの札。待つのをやめたら（取り消されたときも）列から外れる
struct Ticket<'a> {
    account: &'a Account,
    id: u64,
}
impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let others = {
            let mut s = lock(&self.account.state);
            s.waiting.retain(|(id, _)| *id != self.id);
            !s.waiting.is_empty()
        };
        if others {
            self.account.changed.notify_waiters();
        }
    }
}

/// 送っている間だけ持つ枠
struct Permit<'a> {
    account: &'a Account,
    bucket: Arc<Mutex<Bucket>>,
    upload: bool,
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        lock(&self.bucket).end(self.upload);
        {
            let mut s = lock(&self.account.state);
            let n = if self.upload {
                &mut s.uploads
            } else {
                &mut s.active
            };
            *n = n.saturating_sub(1);
        }
        self.account.changed.notify_waiters();
    }
}

fn number(headers: &HeaderMap, name: &str) -> Option<f64> {
    let n: f64 = headers.get(name)?.to_str().ok()?.trim().parse().ok()?;
    (n.is_finite() && n >= 0.0).then_some(n)
}

/// 429 で待つ長さ。ヘッダー（整数の秒）と本文（小数の秒）の長い方
fn retry_after(headers: &HeaderMap, body: &Value) -> Duration {
    let body = body["retry_after"]
        .as_f64()
        .filter(|s| s.is_finite() && *s >= 0.0);
    match (number(headers, "retry-after"), body) {
        (None, None) => DEFAULT_RETRY_AFTER,
        (a, b) => {
            let secs = a.unwrap_or(0.0).max(b.unwrap_or(0.0));
            Duration::from_secs_f64(secs.clamp(0.1, MAX_RETRY_AFTER.as_secs_f64()))
        }
    }
}

impl Account {
    /// ログインし直した: 前に 401 で止めた分を解く
    pub fn allow_login(&self) {
        lock(&self.state).unauthorized = false;
    }

    fn unauthorized(&self) -> bool {
        lock(&self.state).unauthorized
    }

    fn check(&self, c: &Call, kind: &guard::Kind, hooks: &dyn Hooks) -> Result<(), ApiError> {
        if self.unauthorized() {
            hooks.log(&c.method, c.path, "not sent (unauthorized)");
            return Err(ApiError::Unauthorized);
        }
        match self.guard.check(&c.method, kind) {
            Some(paused) if c.discord => {
                hooks.log(&c.method, c.path, "not sent (paused)");
                Err(ApiError::Paused(paused))
            }
            _ => Ok(()),
        }
    }

    fn try_take(&self, id: u64, route: &Route, upload: bool) -> Result<Permit<'_>, Wait> {
        let now = Instant::now();
        let mut s = lock(&self.state);
        if s.confirming {
            return Err(Wait::Change);
        }
        if let Some(until) = s.global_until.filter(|t| *t > now) {
            return Err(Wait::Until(until));
        }
        // 同じパスあては、頼まれた順に送る
        let first = s
            .waiting
            .iter()
            .find(|(_, key)| key.split_once(' ') == Some((&route.major, &route.template)));
        if first.is_some_and(|(first, _)| *first != id) {
            return Err(Wait::Change);
        }
        if (upload && s.uploads >= UPLOADS) || (!upload && s.active >= CONCURRENT) {
            return Err(Wait::Change);
        }
        let bucket = s.bucket(route, now);
        if let Some(wait) = lock(&bucket).wait(now) {
            return Err(wait);
        }
        let second = Duration::from_secs(1);
        while s
            .recent
            .front()
            .is_some_and(|t| now.duration_since(*t) >= second)
        {
            s.recent.pop_front();
        }
        if s.recent.len() >= PER_SECOND {
            return Err(Wait::Until(s.recent[0] + second));
        }
        s.recent.push_back(now);
        if upload {
            s.uploads += 1;
        } else {
            s.active += 1;
        }
        {
            let mut b = lock(&bucket);
            b.begin(upload);
            b.remaining = b.remaining.map(|n| n.saturating_sub(1));
        }
        Ok(Permit {
            account: self,
            bucket,
            upload,
        })
    }

    /// 送ってよくなるまで待つ。deadline までに送れないと分かったら、待たずに失敗にする
    async fn acquire(
        &self,
        c: &Call<'_>,
        route: &Route,
        kind: &guard::Kind,
        hooks: &dyn Hooks,
        deadline: Instant,
    ) -> Result<Permit<'_>, ApiError> {
        self.check(c, kind, hooks)?;
        let ticket = {
            let mut s = lock(&self.state);
            if s.waiting.len() >= MAX_QUEUE {
                hooks.log(&c.method, c.path, "not sent (queue full)");
                return Err(ApiError::Busy);
            }
            let id = self.seq.fetch_add(1, Ordering::Relaxed);
            s.waiting
                .push((id, format!("{} {}", route.major, route.template)));
            Ticket { account: self, id }
        };
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // 調べてから待つまでの間の知らせを取りこぼさないよう、先に待ち始める
            changed.as_mut().enable();
            // 待っている間に、ほかの応答で止まったかもしれない
            self.check(c, kind, hooks)?;
            match self.try_take(ticket.id, route, c.upload) {
                Ok(permit) => return Ok(permit),
                Err(Wait::Until(until)) if until > deadline => {
                    hooks.log(&c.method, c.path, "not sent (rate limited)");
                    return Err(ApiError::RateLimited(until - Instant::now()));
                }
                Err(Wait::Until(until)) => tokio::select! {
                    _ = tokio::time::sleep_until(until) => {}
                    _ = changed => {}
                },
                Err(Wait::Change) => {
                    if tokio::time::timeout_at(deadline, changed).await.is_err() {
                        hooks.log(&c.method, c.path, "not sent (queue timeout)");
                        return Err(ApiError::Busy);
                    }
                }
            }
        }
    }

    /// 応答のヘッダーから、バケットの残り回数を覚える
    fn learn(&self, route: &Route, permit: &mut Permit, headers: &HeaderMap) {
        let now = Instant::now();
        if let Some(hash) = headers
            .get("x-ratelimit-bucket")
            .and_then(|h| h.to_str().ok())
            .filter(|h| h.len() <= 128)
        {
            let mut s = lock(&self.state);
            if s.hashes.get(&route.template).map(String::as_str) != Some(hash) {
                if s.hashes.len() >= 512 {
                    s.hashes.clear();
                }
                s.hashes.insert(route.template.clone(), hash.to_owned());
                // 同じバケットを使う別のパスがあれば、以後はそちらと一緒に数える
                let shared = s.bucket(route, now);
                drop(s);
                if !Arc::ptr_eq(&shared, &permit.bucket) {
                    lock(&shared).begin(permit.upload);
                    lock(&permit.bucket).end(permit.upload);
                    permit.bucket = shared;
                }
            }
        }
        let mut b = lock(&permit.bucket);
        b.seen = true;
        if let Some(limit) = number(headers, "x-ratelimit-limit") {
            b.limit = Some(limit as u32);
        }
        if let (Some(left), Some(after)) = (
            number(headers, "x-ratelimit-remaining"),
            number(headers, "x-ratelimit-reset-after"),
        ) {
            // まだ応答の来ていない分は、残りから引いておく
            b.remaining = Some((left as u32).saturating_sub(b.in_flight.saturating_sub(1)));
            let after = after.min(MAX_RETRY_AFTER.as_secs_f64());
            b.reset_at = Some(now + Duration::from_secs_f64(after));
        }
    }

    /// 401・403・429 を数え、続きすぎていたら止める
    fn note_invalid(&self, hooks: &dyn Hooks) {
        let now = Instant::now();
        let many = {
            let mut s = lock(&self.state);
            while s
                .invalid
                .front()
                .is_some_and(|t| now.duration_since(*t) >= INVALID_WINDOW)
            {
                s.invalid.pop_front();
            }
            s.invalid.push_back(now);
            let many = s.invalid.len() >= INVALID_LIMIT;
            if many {
                s.invalid.clear();
            }
            many
        };
        if many {
            hooks.paused(&self.guard.pause_for_errors());
            self.changed.notify_waiters();
        }
    }

    /// 送って、成功した応答の本文を返す。同じ GET が送られている途中なら、その結果を使う
    pub async fn send(
        &self,
        c: &Call<'_>,
        hooks: &dyn Hooks,
        build: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder + Send + Sync,
    ) -> Result<Arc<[u8]>, ApiError> {
        if c.method != Method::GET {
            let result = self.send_once(c, hooks, &build, || {}).await;
            // 書き込みより前に送った GET には、このあとの GET を相乗りさせない
            lock(&self.flights).clear();
            return result;
        }
        /// 送り終えた・取り消されたら、途中の印を外す
        struct Landing<'a>(&'a Account, &'a str, u64);
        impl Drop for Landing<'_> {
            fn drop(&mut self) {
                let mut flights = lock(&self.0.flights);
                if flights.get(self.1).is_some_and(|f| f.id == self.2) {
                    flights.remove(self.1);
                }
            }
        }
        loop {
            let id = self.seq.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = tokio::sync::watch::channel(None);
            let join = {
                let mut flights = lock(&self.flights);
                match flights.get(c.path) {
                    Some(f) if f.sent_at.is_none_or(|t| t.elapsed() < JOIN_WINDOW) => {
                        Some(f.result.clone())
                    }
                    _ => {
                        let flight = Flight {
                            id,
                            sent_at: None,
                            result: rx,
                        };
                        flights.insert(c.path.to_owned(), flight);
                        None
                    }
                }
            };
            if let Some(mut result) = join {
                self.stats.update(|s| s.deduped += 1);
                let done = match result.wait_for(|r| r.is_some()).await {
                    Ok(r) => r.clone(),
                    // 先に送っていた側が取り消された: 自分で送る
                    Err(_) => None,
                };
                match done {
                    Some(r) => return r,
                    None => continue,
                }
            }
            let _landing = Landing(self, c.path, id);
            let result = self
                .send_once(c, hooks, &build, || {
                    if let Some(f) = lock(&self.flights).get_mut(c.path) {
                        if f.id == id {
                            f.sent_at = Some(Instant::now());
                        }
                    }
                })
                .await;
            let _ = tx.send(Some(result.clone()));
            return result;
        }
    }

    async fn send_once(
        &self,
        c: &Call<'_>,
        hooks: &dyn Hooks,
        build: &(impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder + Send + Sync),
        sending: impl Fn() + Send + Sync,
    ) -> Result<Arc<[u8]>, ApiError> {
        let route = Route::new(&c.method, c.path);
        let kind = guard::classify(&c.method, c.path, c.body);
        let deadline = Instant::now() + c.max_wait;
        let mut attempt = 0;
        loop {
            let mut permit = self.acquire(c, &route, &kind, hooks, deadline).await?;
            sending();
            self.stats.rest(&route.template);
            let req = build(
                c.http
                    .request(c.method.clone(), format!("{}{}", c.base, c.path))
                    .header(reqwest::header::AUTHORIZATION, c.token),
            );
            let r = match paced(req.send()).await {
                Ok(r) => r,
                Err(e) => {
                    hooks.log(&c.method, c.path, "failed (network)");
                    return Err(network_error(e));
                }
            };
            let status = r.status();
            self.learn(&route, &mut permit, r.headers());
            if status.is_success() {
                hooks.log(&c.method, c.path, status.as_str());
                return match paced(r.bytes()).await {
                    Ok(b) => Ok(Arc::from(&b[..])),
                    // 書き込みは済んでいる。本文が読めなくても失敗にしない（送り直すと二重になる）
                    Err(_) if c.method != Method::GET => Ok(Arc::from(&[][..])),
                    Err(e) => Err(network_error(e)),
                };
            }
            let headers = r.headers().clone();
            let text = paced(r.text()).await.unwrap_or_default();
            let body = serde_json::from_str::<Value>(&text).ok();
            let code = body.as_ref().and_then(|v| v["code"].as_u64());
            let wait = (status == 429)
                .then(|| retry_after(&headers, body.as_ref().unwrap_or(&Value::Null)));
            let observed = c
                .discord
                .then(|| self.guard.observe(&kind, status.as_u16(), &text, wait))
                .flatten();
            let mut result = status.as_str().to_owned();
            if let Some(code) = code {
                result += &format!(" code={code}");
            }
            if let Some((paused, _)) = &observed {
                result += &format!(" {:?}", paused.reason);
            }
            hooks.log(&c.method, c.path, &result);
            let scope = headers
                .get("x-ratelimit-scope")
                .and_then(|h| h.to_str().ok())
                .unwrap_or("");
            self.stats.failed(status.as_u16());
            // shared の 429 は自分のせいではないので、Discord も無効なリクエストに数えない
            let invalid =
                matches!(status.as_u16(), 401 | 403) || (status == 429 && scope != "shared");
            if invalid && c.discord {
                self.note_invalid(hooks);
            }
            if let Some((paused, new)) = observed {
                if new {
                    hooks.paused(&paused);
                }
                self.changed.notify_waiters();
                if status == 429 {
                    return Err(ApiError::Paused(paused));
                }
            }
            match status.as_u16() {
                429 => {
                    let wait = wait.unwrap_or(DEFAULT_RETRY_AFTER);
                    let until = Instant::now() + wait;
                    let global = headers.contains_key("x-ratelimit-global")
                        || scope == "global"
                        || body.as_ref().is_some_and(|v| v["global"] == true);
                    if global {
                        let mut s = lock(&self.state);
                        s.global_until = Some(s.global_until.map_or(until, |t| t.max(until)));
                    } else {
                        let mut b = lock(&permit.bucket);
                        b.blocked_until = Some(b.blocked_until.map_or(until, |t| t.max(until)));
                    }
                    drop(permit);
                    // 低速モード: 待って勝手に送らず、理由を伝える
                    if code == Some(SLOW_MODE) {
                        return Err(http_error(c, status, text));
                    }
                    if attempt == RETRIES || body.is_none() {
                        return Err(ApiError::RateLimited(wait));
                    }
                    attempt += 1;
                }
                // 二段階認証の求めなど、この操作だけの 401 では全体を止めない
                401 if matches!(code, None | Some(0 | 40001 | 50014)) => {
                    drop(permit);
                    if self.token_is_dead(c, hooks).await {
                        return Err(ApiError::Unauthorized);
                    }
                    return Err(http_error(c, status, text));
                }
                _ => return Err(http_error(c, status, text)),
            }
        }
    }

    /// 401 を受けた: ほかの送信を止め、本当にトークンが無効かを /users/@me で 1 度だけ確かめる
    async fn token_is_dead(&self, c: &Call<'_>, hooks: &dyn Hooks) -> bool {
        const ME: &str = "/users/@me";
        /// 確かめ終わった・途中でやめたら、待たせていた送信を進める
        struct Confirming<'a>(&'a Account);
        impl Drop for Confirming<'_> {
            fn drop(&mut self) {
                lock(&self.0.state).confirming = false;
                self.0.changed.notify_waiters();
            }
        }
        let mut waited = false;
        let _confirming = loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut s = lock(&self.state);
                if s.unauthorized {
                    return true;
                }
                if !s.confirming {
                    // ほかの 401 で確かめた結果を使う（トークンは有効だった）
                    if waited {
                        return false;
                    }
                    s.confirming = true;
                    break Confirming(self);
                }
            }
            // ほかの 401 で確かめている途中。知らせはほかの応答でも来るので、終わるまで見直す
            waited = true;
            changed.await;
        };
        let dead = c.method == Method::GET && c.path == ME || {
            self.stats.rest("GET /users/@me");
            let probe = c
                .http
                .get(format!("{}{ME}", c.base))
                .header(reqwest::header::AUTHORIZATION, c.token);
            let r = paced(probe.send()).await;
            let status = r.map(|r| r.status().as_u16()).unwrap_or(0);
            hooks.log(&Method::GET, ME, &format!("{status} (confirm 401)"));
            if status == 401 {
                self.stats.failed(401);
            }
            status == 401
        };
        if dead {
            lock(&self.state).unauthorized = true;
            hooks.unauthorized();
        }
        dead
    }

    /// identify を送ってよくなるまでの時間
    pub fn identify_wait(&self) -> Duration {
        let now = Instant::now();
        let mut s = lock(&self.state);
        while s
            .identifies
            .front()
            .is_some_and(|t| now.duration_since(*t) >= IDENTIFY_WINDOW)
        {
            s.identifies.pop_front();
        }
        let mut at = now;
        if let Some(last) = s.identifies.back() {
            at = at.max(*last + IDENTIFY_INTERVAL);
        }
        if s.identifies.len() >= IDENTIFY_LIMIT {
            at = at.max(s.identifies[s.identifies.len() - IDENTIFY_LIMIT] + IDENTIFY_WINDOW);
        }
        at - now
    }

    /// Gateway へ op を送った
    pub fn gateway_sent(&self, op: u64) {
        if op == 2 {
            lock(&self.state).identifies.push_back(Instant::now());
        }
        self.stats.gateway();
    }

    /// 今の統計（画面に出すとき）
    pub fn snapshot(&self) -> Snapshot {
        let (pending, active, unauthorized) = {
            let s = lock(&self.state);
            (s.waiting.len(), s.active + s.uploads, s.unauthorized)
        };
        let mut out = self.stats.snapshot();
        out.pending = pending;
        out.active = active;
        if unauthorized {
            out.stops.push(ApiError::Unauthorized.to_string());
        }
        out.stops
            .extend(self.guard.active().iter().map(Paused::to_string));
        let wait = lock(&self.state)
            .global_until
            .and_then(|t| t.checked_duration_since(Instant::now()));
        if let Some(wait) = wait.filter(|w| !w.is_zero()) {
            out.stops.push(ApiError::RateLimited(wait).to_string());
        }
        out
    }
}

fn http_error(c: &Call, status: reqwest::StatusCode, body: String) -> ApiError {
    ApiError::Http(HttpError {
        status: status.as_u16(),
        head: format!("{} {}: {status}", c.method, c.path),
        body,
    })
}

/// URL には ID が入るので、表示からは外す
fn network_error(e: reqwest::Error) -> ApiError {
    ApiError::Network {
        maybe_sent: !(e.is_connect() || e.is_builder()),
        text: format!("{:#}", anyhow::Error::new(e.without_url())),
    }
}

/// 直近 60 秒の回数。1 秒ごとに数えるので、増えても大きさは変わらない
struct Minute {
    slots: [u32; 60],
    /// slots の最後が指す秒
    second: u64,
}
impl Default for Minute {
    fn default() -> Self {
        Self {
            slots: [0; 60],
            second: 0,
        }
    }
}
impl Minute {
    fn advance(&mut self) {
        static START: OnceLock<Instant> = OnceLock::new();
        let now = START.get_or_init(Instant::now).elapsed().as_secs();
        // 60 秒より長く空いたら全部消す
        for s in (self.second + 1..=now).rev().take(60) {
            self.slots[(s % 60) as usize] = 0;
        }
        self.second = self.second.max(now);
    }
    fn add(&mut self) {
        self.advance();
        self.slots[(self.second % 60) as usize] += 1;
    }
    fn sum(&mut self) -> u32 {
        self.advance();
        self.slots.iter().sum()
    }
}

/// 件数だけの統計。ID・本文・トークンは入れない
#[derive(Default)]
pub struct StatsData {
    rest: Minute,
    gateway: Minute,
    endpoints: HashMap<String, u64>,
    plugins: HashMap<String, u64>,
    failures: [u64; 3],
    pub reconnects: u64,
    pub deduped: u64,
    /// つながっている Gateway の数
    pub connections: usize,
    /// Gateway につなぎ直すのをやめた理由
    pub gateway_stop: Option<String>,
}
#[derive(Default)]
pub struct Stats(Mutex<StatsData>);

/// 種類が増え続けないよう、超えた分は「その他」にまとめる
const MAX_NAMES: usize = 64;
fn count(map: &mut HashMap<String, u64>, name: &str) {
    let name = if map.contains_key(name) || map.len() < MAX_NAMES {
        name
    } else {
        "…"
    };
    *map.entry(name.to_owned()).or_default() += 1;
}

impl Stats {
    pub fn update(&self, f: impl FnOnce(&mut StatsData)) {
        f(&mut lock(&self.0));
    }
    fn rest(&self, template: &str) {
        self.update(|s| {
            s.rest.add();
            count(&mut s.endpoints, template);
        });
    }
    fn gateway(&self) {
        self.update(|s| s.gateway.add());
    }
    fn failed(&self, status: u16) {
        if let Some(i) = [429, 401, 403].iter().position(|s| *s == status) {
            self.update(|s| s.failures[i] += 1);
        }
    }
    pub fn plugin_send(&self, plugin: &str) {
        self.update(|s| count(&mut s.plugins, plugin));
    }
    fn snapshot(&self) -> Snapshot {
        let mut s = lock(&self.0);
        let sorted = |m: &HashMap<String, u64>| {
            let mut v: Vec<_> = m.iter().map(|(k, n)| (k.clone(), *n)).collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            v
        };
        Snapshot {
            rest_per_minute: s.rest.sum(),
            gateway_per_minute: s.gateway.sum(),
            endpoints: sorted(&s.endpoints),
            plugins: sorted(&s.plugins),
            rate_limited: s.failures[0],
            unauthorized: s.failures[1],
            forbidden: s.failures[2],
            reconnects: s.reconnects,
            deduped: s.deduped,
            connections: s.connections,
            stops: s.gateway_stop.iter().cloned().collect(),
            pending: 0,
            active: 0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub rest_per_minute: u32,
    pub gateway_per_minute: u32,
    /// 多い順
    pub endpoints: Vec<(String, u64)>,
    pub plugins: Vec<(String, u64)>,
    pub rate_limited: u64,
    pub unauthorized: u64,
    pub forbidden: u64,
    pub reconnects: u64,
    pub deduped: u64,
    pub pending: usize,
    pub active: usize,
    pub connections: usize,
    /// 通信を止めている理由
    pub stops: Vec<String>,
}
