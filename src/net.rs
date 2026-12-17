use std::time::Duration;

use anyhow::{bail, Result};
#[cfg(test)]
use futures_util::SinkExt;
#[cfg(test)]
use futures_util::StreamExt;
use reqwest::{header::AUTHORIZATION, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::tungstenite::Message as WsMsg;

use crate::model::{
    self, Channel, Embed, Guild, Member, Message, Presence, ProfileData, Role, User, VoiceState,
};
use crate::voice::VoiceCtl;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

mod fluxer;
mod rest;
#[cfg(test)]
use crate::inflate::Inflater;
#[allow(unused_imports)]
pub use rest::encode;
pub use rest::ApiCall;
#[allow(unused_imports)]
pub use rest::{
    call_connect, request_guild_members, stream_create, stream_delete, stream_set_paused,
    stream_watch,
};

impl Api {
    /// ApiCall を実行して、返ってきた JSON（本文がなければ Null）を返す
    async fn call(&self, call: &ApiCall) -> anyhow::Result<Value> {
        let (method, path, body) = call.route();
        let r = self.request(method, &path, body.as_ref()).await?;
        let bytes = r.bytes().await?;
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
}

/// 計測用のテストがつなぐ Discord のゲートウェイ（本番は Service::gateway_url）
#[cfg(test)]
const GATEWAY: &str = "wss://gateway.discord.gg/?v=10&encoding=json&compress=zlib-stream";
#[cfg(test)]
const API: &str = "https://discord.com/api/v10";

/// テキスト・圧縮バイナリのどちらで届いても JSON にする。まだ途中なら None
#[cfg(test)]
fn decode_frame(msg: &WsMsg, inflater: &mut Inflater) -> Result<Option<Value>> {
    decode_frame_as(msg, inflater)
}

#[cfg(test)]
use crate::gateway::{decode_frame_as, GatewayFrame};

/// RISCORD_DEBUG_TYPING を付けて起動したときだけ、入力中まわりの動きを標準エラーに出す
pub fn debug_typing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RISCORD_DEBUG_TYPING").is_some())
}

fn identify_properties() -> Value {
    json!({ "os": "Linux", "browser": "Discord Client", "device": "" })
}

/// メッセージ送信の追加の指定（同梱プラグイン用）
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SendExtra {
    /// 4096 = 通知を鳴らさない（@silent）
    pub flags: u64,
    /// allowed_mentions（None は Discord の既定）
    pub allowed_mentions: Option<Value>,
    /// 本文より前に、この順で 1 通ずつ送る（長文の分割）
    pub before: Vec<String>,
    pub tts: bool,
}

pub enum Cmd {
    LoadGuildChannels(String),
    /// サーバー一覧と DM 一覧を取り直す（一から identify し直したあと）
    ReloadLists,
    /// メンバー一覧のうち、見えている範囲だけを購読する（公式クライアントと同じ op 37）。
    /// ranges は [先頭, 末尾] の組（例: [[0, 99], [100, 199]]）
    SubscribeMembers {
        guild_id: String,
        channel_id: String,
        ranges: Vec<[u32; 2]>,
    },
    LoadMessages(String),
    /// before より古いメッセージを読み足す（上へスクロールしたとき）
    LoadOlder {
        channel_id: String,
        before: String,
    },
    /// reply_to = 返信先のメッセージID
    /// files = 添付ファイル（名前, 中身）
    Send {
        channel_id: String,
        content: String,
        reply_to: Option<String>,
        files: Vec<(String, Vec<u8>)>,
        /// プラグインが足す送り方（フラグ・メンションの扱い・分けて送る前半）
        extra: SendExtra,
    },
    Edit {
        channel_id: String,
        id: String,
        content: String,
        /// LateAttachments: 編集で足すファイル（名前, 中身）
        files: Vec<(String, Vec<u8>)>,
    },
    Delete {
        channel_id: String,
        id: String,
    },
    LoadSticker {
        id: String,
        format: u8,
    },
    /// online / idle / dnd / invisible
    SetStatus(String),
    /// アクティビティに「Riscord をプレイ中」を出すか
    SetActivity(bool),
    LoadProfile {
        user_id: String,
        guild_id: Option<String>,
    },
    /// 自分のプロフィールを変える。None は変えない。空の文字列は消す。avatar は Some(None) で削除、Some(Some(data URI)) で変更
    UpdateProfile {
        global_name: Option<String>,
        pronouns: Option<String>,
        bio: Option<String>,
        avatar: Option<Option<String>>,
    },
    /// ボイスチャンネル / DM通話に入る。ring=true なら相手を呼び出す
    JoinVoice {
        guild_id: Option<String>,
        channel_id: String,
        ring: bool,
    },
    LeaveVoice,
    /// ログアウト: VC から抜け（op 4）、ゲートウェイを閉じてから通信を終える（長くても約 2 秒）。
    /// 送らずに Cmd の送り手を捨てたときも同じように片付ける
    #[allow(dead_code)]
    Shutdown,
    /// ミュート・スピーカーミュートが変わったのを Discord に伝える
    VoiceFlags,
    /// 着信を拒否する
    StopRinging(String),
    /// サウンドボードの音を手元で鳴らす（CDN から取って復号し、受信の音声に混ぜる）
    PlaySound {
        sound_id: String,
        volume: f32,
    },
    /// 画面共有を始める（共有する画面をポータルで選んでもらう）/ やめる
    StartStream(crate::golive::media::QualityPreset),
    StopStream,
    /// 配信を見る（配信の鍵。golive::stream_key）/ 見るのをやめる
    WatchStream(String),
    StopWatching,
    /// message_id までを既読にする（公式クライアントなど他の端末にも反映される）
    Ack {
        channel_id: String,
        message_id: String,
    },
    /// REST API をどれでも呼ぶ（src/net/rest.rs）。結果は Event::Api { id, .. } で返る
    Api {
        id: u64,
        call: ApiCall,
    },
    /// ゲートウェイにそのまま送る（{"op": …, "d": …}。rest.rs の request_guild_members などで作る）
    Gateway(Value),
}

/// つながったときの状態の文字（表示はせず、つながっているかの目印として比べる）
pub const STATUS_CONNECTED: &str = "接続済み";

#[derive(Clone, Debug, PartialEq)]
pub enum VoiceStatus {
    Connecting {
        guild_id: Option<String>,
        channel_id: String,
    },
    Connected {
        guild_id: Option<String>,
        channel_id: String,
    },
    Disconnected,
    Error(String),
}

pub enum Event {
    Me(User),
    AuthFailed,
    LoginFailed,
    MessagesFailed(String),
    AckSucceeded {
        channel_id: String,
        message_id: String,
    },
    /// 既読通知が Discord に届かなかった。古い失敗が新しい通知を消さないよう ID を含める。
    AckFailed {
        channel_id: String,
        message_id: String,
    },
    ComposeResult {
        channel_id: String,
        result: Result<Option<Message>, ()>,
    },
    /// 分けて送った長文の前半だけが届いた。remaining は届いていない残り（ComposeResult の Err の直前に送る）。
    /// 全文を戻して送り直すと、届いた分がもう一度投稿されてしまうため
    ComposePartial {
        channel_id: String,
        remaining: String,
    },
    /// 送信・編集が Discord に断られた（確実に届いていない）。理由を添えて ComposeResult の直前に送る
    ComposeRejected {
        channel_id: String,
        reason: String,
    },
    Guilds(Vec<Guild>),
    Dms(Vec<Channel>),
    GuildChannels(String, Vec<Channel>),
    GuildRoles(String, Vec<Role>),
    GuildMembers(String, Vec<Member>),
    /// メンバー一覧の差分（GUILD_MEMBER_LIST_UPDATE）。メンバーの中身は GuildMembers で別に送る
    MemberList {
        guild_id: String,
        list_id: String,
        groups: Vec<(String, u32)>,
        ops: Vec<ListOp>,
    },
    /// 一からつながった（READY）。購読などはやり直しになる
    GatewayReady,
    Messages(String, Vec<Message>),
    /// このチャンネルを見る権限がない
    NoAccess(String),
    /// LoadOlder の結果（古い順）。失敗したら None
    OlderMessages {
        channel_id: String,
        before: String,
        messages: Option<Vec<Message>>,
    },
    MessageCreate(Message),
    MessageUpdate {
        channel_id: String,
        id: String,
        content: Option<String>,
        embeds: Option<Vec<Embed>>,
        pinned: Option<bool>,
        /// 本文・埋め込み・ピン以外の変更（メンション・添付・投票など）
        edit: Option<Box<crate::model::MessageEdit>>,
    },
    MessageDelete {
        channel_id: String,
        id: String,
    },
    Status(String),
    Error(String),
    Sticker(String, Result<crate::sticker::Frames, String>),
    Presences(Vec<(String, Presence)>),
    /// 自分の見え方（Discord が全セッションをまとめたもの。アクティビティを含む）
    OwnPresence(Presence),
    Profile {
        key: String,
        result: Result<ProfileData, String>,
    },
    /// UpdateProfile の結果。失敗したら利用者向けの理由
    ProfileSaved(Result<(), String>),
    VoiceStates(Vec<VoiceState>),
    Voice(VoiceStatus),
    /// 画面共有（配信・視聴）の状態
    Stream(crate::golive::StreamEvent),
    /// DM通話の状態（呼び出し中のユーザー）
    Call {
        channel_id: String,
        ringing: Vec<String>,
    },
    CallEnded(String),
    /// Cmd::Api の結果。失敗したら理由
    Api {
        id: u64,
        call: ApiCall,
        result: Result<Value, String>,
    },
    /// 個別に扱っていないゲートウェイのイベント（rest::FORWARDED_EVENTS）。t は種類、d は中身
    Gateway {
        t: String,
        d: Value,
    },
    /// READY のうち、自分の設定まわり（user_guild_settings / read_state / relationships / user_settings_proto）
    ReadyExtra(Value),
    /// サーバーごとのカスタム絵文字（READY）
    GuildEmojis(Vec<(String, Vec<model::Emoji>)>),
}

enum VoiceMsg {
    Join {
        guild_id: Option<String>,
        channel_id: String,
        ring: bool,
    },
    Leave,
    Flags,
    State(Value),
    Server(Value),
    Stream(crate::golive::Msg),
    /// ボイスサーバーへの接続を待っていたタスクの結果。gen が今の試行と違えば古いので捨てる
    Connected {
        gen: u64,
        result: Result<(), String>,
    },
    /// ゲートウェイに一からログインし直した（READY。RESUMED では送らない）。session_id はそのセッションのもの
    Ready(Option<String>),
    /// ログアウト: VC から抜け（op 4 を送り）、済んだら知らせて終わる
    Shutdown(tokio::sync::oneshot::Sender<()>),
}

#[derive(Clone)]
struct Tx {
    tx: std::sync::mpsc::Sender<Event>,
    ctx: crate::wake::Waker,
}

impl Tx {
    fn send(&self, e: Event) {
        let _ = self.tx.send(e);
        self.ctx.wake();
    }

    /// 急がない更新（オンライン状態など）。大きいサーバーでは毎秒大量に届くので、
    /// 1件ごとに描き直さず 250ms 以内にまとめて1回にする
    fn send_lazy(&self, e: Event) {
        let _ = self.tx.send(e);
        self.ctx.wake_after(std::time::Duration::from_millis(250));
    }
}

/// メンバー一覧の1行
#[derive(Clone, Debug, PartialEq)]
pub enum ListItem {
    /// グループの見出し（"online" / "offline" / ロールID, 人数）
    Group(String, u32),
    /// メンバー（ユーザーID）
    Member(String),
}

/// メンバー一覧への変更（Discord が送ってくる順に当てる）
#[derive(Clone, Debug, PartialEq)]
pub enum ListOp {
    Sync {
        range: [u32; 2],
        items: Vec<ListItem>,
    },
    Insert {
        index: usize,
        item: ListItem,
    },
    Update {
        index: usize,
        item: ListItem,
    },
    Delete {
        index: usize,
    },
    Invalidate {
        range: [u32; 2],
    },
}

fn member_subscription(guild_id: &str, channel_id: &str, ranges: &[[u32; 2]]) -> Value {
    let mut channels = serde_json::Map::new();
    channels.insert(channel_id.to_string(), json!(ranges));
    let mut subs = serde_json::Map::new();
    subs.insert(
        guild_id.to_string(),
        json!({ "typing": true, "activities": true, "threads": true, "channels": channels }),
    );
    json!({ "op": 37, "d": { "subscriptions": subs } })
}

/// 自分の見え方（ステータスと、アクティビティに Riscord を出すか）。接続するたびと変えたときに Discord へ送る
#[derive(Clone)]
pub struct MyPresence {
    pub status: String,
    pub activity: bool,
}

pub fn spawn(
    token: String,
    service: crate::service::Service,
    status: MyPresence,
    ctx: crate::wake::Waker,
    ctl: Arc<VoiceCtl>,
) -> (UnboundedSender<Cmd>, std::sync::mpsc::Receiver<Event>) {
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (ev_tx, ev_rx) = std::sync::mpsc::channel();
    let tx = Tx { tx: ev_tx, ctx };
    std::thread::spawn(move || {
        // 作れなかったときに黙って落ちると、画面は「接続中」のまま何も起きないので、失敗として知らせる
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(io_workers())
            .thread_name("net")
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("通信の準備に失敗: {e}");
                return tx.send(Event::LoginFailed);
            }
        };
        rt.block_on(run(token, service, status, tx, cmd_rx, ctl));
    });
    (cmd_tx, ev_rx)
}

/// 通信用ランタイムのワーカー数。仕事はほぼ通信の待ちで、重いデコードは spawn_blocking に逃がしているので、
/// コア数に合わせて増やしても速くならない（実測で CPU 時間は 2〜8 で差なし）。
/// 一方ワーカー 1 つごとに RSS が約 2MB 増え、アカウント（区画）ごとに積み上がるので 2〜4 に抑える
pub fn io_workers() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4))
}

#[derive(Clone)]
struct Api {
    /// REST の土台（Discord なら https://discord.com/api/v10。テストでは手元のサーバー）
    base: Arc<str>,
    /// 画像の置き場所。Fluxer につないでいるか（パスや本文の違いを直して送る）もここで分かる
    cdn: crate::service::Cdn,
    http: reqwest::Client,
    token: String,
    /// サーバーごとのロール一覧と取得時刻。プロフィールを開くたびの再取得（1往復 約180ms）を省く。
    /// 古い名前を出し続けないよう ROLE_CACHE_TTL を過ぎたら取り直す（ユーザー判断で採用）
    roles: Arc<Mutex<RoleCache>>,
    /// /users/@me/guilds が返した、サーバーごとの自分の権限（見えるチャンネルを絞るのに使う）
    guild_perms: Arc<GuildPerms>,
    limits: Arc<ApiLimits>,
}

#[derive(Default)]
struct GuildPerms {
    map: Mutex<HashMap<String, u64>>,
    /// /users/@me/guilds を読み終えた回数（成功・失敗とも）。0 の間はチャンネルの絞り込みを待つ
    loaded: tokio::sync::watch::Sender<u64>,
}

impl GuildPerms {
    /// 起動直後で一覧をまだ読み終えていなければ、少しだけ待つ
    /// （待たないと、控えから開いたサーバーで見えないチャンネルまで一覧に出る）
    async fn wait_first_load(&self) {
        let mut rx = self.loaded.subscribe();
        if *rx.borrow_and_update() == 0 {
            let _ = tokio::time::timeout(Duration::from_secs(10), rx.changed()).await;
        }
    }

    fn mark_loaded(&self) {
        self.loaded.send_modify(|n| *n += 1);
    }
}

struct ApiLimits {
    concurrent: tokio::sync::Semaphore,
    uploads: tokio::sync::Semaphore,
    cooldown: tokio::sync::Mutex<tokio::time::Instant>,
    routes: tokio::sync::Mutex<HashMap<String, tokio::time::Instant>>,
}

impl Default for ApiLimits {
    fn default() -> Self {
        Self {
            concurrent: tokio::sync::Semaphore::new(8),
            uploads: tokio::sync::Semaphore::new(2),
            cooldown: tokio::sync::Mutex::new(tokio::time::Instant::now()),
            routes: tokio::sync::Mutex::new(HashMap::new()),
        }
    }
}

/// 1回に取るメッセージ数（API の上限は 100）。これより少なく返ってきたらチャンネルの始まり
pub const HISTORY_PAGE: usize = 50;

const ROLE_CACHE_TTL: Duration = Duration::from_secs(300);

impl Api {
    fn cached_roles(&self, guild_id: &str) -> Option<Vec<Role>> {
        let cache = self.roles.lock().unwrap();
        cache
            .get(guild_id)
            .filter(|(at, _)| at.elapsed() < ROLE_CACHE_TTL)
            .map(|(_, r)| r.clone())
    }

    fn store_roles(&self, guild_id: &str, roles: &[Role]) {
        self.roles.lock().unwrap().insert(
            guild_id.to_string(),
            (std::time::Instant::now(), roles.to_vec()),
        );
    }
}

// サーバー指定の待機時間が不正なら、パニックや無限待機を避けて操作を失敗として返す。
fn retry_delay(value: &Value) -> Result<Duration> {
    let seconds = match value.get("retry_after") {
        None | Some(Value::Null) => 1.0,
        Some(v) => v
            .as_f64()
            .ok_or_else(|| anyhow::anyhow!("invalid retry_after"))?,
    };
    if !seconds.is_finite() || !(0.0..=86_400.0).contains(&seconds) {
        bail!("invalid retry_after");
    }
    Ok(Duration::from_secs_f64(seconds.max(0.1)))
}

/// 429 の Retry-After ヘッダー（秒）。無い・読めないときは None（本文の retry_after を使う）
fn retry_after_header(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let seconds: f64 = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    (seconds.is_finite() && (0.0..=86_400.0).contains(&seconds))
        .then(|| Duration::from_secs_f64(seconds.max(0.1)))
}

/// X-RateLimit-Remaining が 0 なら、X-RateLimit-Reset-After（秒）を返す
fn bucket_exhausted(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let get = |k: &str| headers.get(k)?.to_str().ok()?.trim().parse::<f64>().ok();
    if get("x-ratelimit-remaining")? > 0.0 {
        return None;
    }
    let after = get("x-ratelimit-reset-after")?;
    // 長すぎる値は信用しない（429 のときの扱いと同じく 2 分まで）
    (after.is_finite() && (0.0..=120.0).contains(&after)).then(|| Duration::from_secs_f64(after))
}

impl Api {
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<reqwest::Response> {
        if self.cdn.fluxer {
            let (path, body) = fluxer::rest_route(&method, path, body);
            return self
                .request_with(method, &path, false, |req| match &body {
                    Some(b) => req.json(b),
                    None => req,
                })
                .await;
        }
        self.request_with(method, path, false, |req| match body {
            Some(b) => req.json(b),
            None => req,
        })
        .await
    }

    /// build で本文を付ける（429 で再送するたびに作り直す。multipart は使い回せないため）
    /// upload は添付付きの送信。送り終わるまで時間がかかるので、普通のリクエストとは別の枠で数える
    /// （大きな添付を並べて送っている間に、既読や履歴の読み込みが待たされないように）
    async fn request_with(
        &self,
        method: reqwest::Method,
        path: &str,
        upload: bool,
        build: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        const MAX_RETRIES: usize = 3;
        // パスは discord.com/api の下だけ。".." や "#" で別の場所を指すものは送らない（トークンが付くため）
        if !path_is_safe(path) {
            bail!("invalid API path");
        }
        let route = route_key(&method, path);
        for attempt in 0..=MAX_RETRIES {
            // 待ちを終えてから送る枠を取るまでの間に、同じルートが 429 を受けて待ちが延びることがある。
            // 枠を取ったあとにもう一度確かめ、待つ必要があれば枠を返して待ち直す（429 を重ねて踏まない）
            let _permit = tokio::time::timeout(Duration::from_secs(120), async {
                loop {
                    loop {
                        let until = self.cooldown_until(&route).await;
                        if until <= tokio::time::Instant::now() {
                            break;
                        }
                        tokio::time::sleep_until(until).await;
                    }
                    let permit = if upload {
                        &self.limits.uploads
                    } else {
                        &self.limits.concurrent
                    }
                    .acquire()
                    .await?;
                    if self.cooldown_until(&route).await <= tokio::time::Instant::now() {
                        return Ok::<_, tokio::sync::AcquireError>(permit);
                    }
                }
            })
            .await??;
            let base = &*self.base;
            let req = build(
                self.http
                    .request(method.clone(), format!("{base}{path}"))
                    .header(AUTHORIZATION, &self.token),
            );
            let r = req.send().await?;
            match r.status() {
                StatusCode::TOO_MANY_REQUESTS => {
                    if attempt == MAX_RETRIES {
                        bail!(
                            "{}",
                            tr!(
                                "Discord のレート制限: 再試行回数を超えました",
                                "Discord rate limit: too many retries",
                                "Discord 速率限制：超过重试次数",
                            )
                        );
                    }
                    // 待ち時間はまずヘッダーから。本文が JSON でない 429 は Cloudflare の締め出しなので、待っても無駄
                    let header = retry_after_header(r.headers());
                    let text = r.text().await.unwrap_or_default();
                    let Ok(v) = serde_json::from_str::<Value>(&text) else {
                        bail!(
                            "{}",
                            tr!(
                                "Discord への接続が一時的に制限されています。しばらく待ってから試してください",
                                "Access to Discord is temporarily blocked. Please wait a while and try again",
                                "与 Discord 的连接暂时受到限制。请稍后再试",
                            )
                        );
                    };
                    let delay = match header {
                        Some(delay) => delay,
                        None => retry_delay(&v)?,
                    };
                    if delay > Duration::from_secs(120) {
                        bail!(
                            "{}",
                            tr!(
                                "Discord のレート制限: 待機時間が長すぎます",
                                "Discord rate limit: the wait is too long",
                                "Discord 速率限制：等待时间过长",
                            )
                        );
                    }
                    let deadline = tokio::time::Instant::now() + delay;
                    if v["global"].as_bool().unwrap_or(false) {
                        let mut until = self.limits.cooldown.lock().await;
                        *until = (*until).max(deadline);
                    } else {
                        let mut routes = self.limits.routes.lock().await;
                        routes.retain(|_, until| *until > tokio::time::Instant::now());
                        let until = routes.entry(route.clone()).or_insert(deadline);
                        *until = (*until).max(deadline);
                    }
                }
                StatusCode::UNAUTHORIZED => return Err(anyhow::Error::msg(UnauthorizedMarker)),
                s if !s.is_success() => {
                    self.note_bucket(&route, r.headers()).await;
                    let body = r.text().await.unwrap_or_default();
                    return Err(anyhow::Error::new(HttpError {
                        status: s.as_u16(),
                        head: format!("{method} {path}: {s}"),
                        body,
                    }));
                }
                _ => {
                    self.note_bucket(&route, r.headers()).await;
                    return Ok(r);
                }
            }
        }
        unreachable!()
    }

    /// そのルートに送ってよくなる時刻（全体の待ちとルートの待ちの遅い方）
    async fn cooldown_until(&self, route: &str) -> tokio::time::Instant {
        let global = *self.limits.cooldown.lock().await;
        let local = self.limits.routes.lock().await.get(route).copied();
        local.map_or(global, |l| global.max(l))
    }

    /// バケットの残りが 0 なら、429 を踏む前にリセットまで待つよう覚えておく
    async fn note_bucket(&self, route: &str, headers: &reqwest::header::HeaderMap) {
        if let Some(wait) = bucket_exhausted(headers) {
            let deadline = tokio::time::Instant::now() + wait;
            let mut routes = self.limits.routes.lock().await;
            let until = routes.entry(route.to_owned()).or_insert(deadline);
            *until = (*until).max(deadline);
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        Ok(self
            .request(reqwest::Method::GET, path, None)
            .await?
            .json()
            .await?)
    }

    async fn post(&self, path: &str, body: &Value) -> Result<()> {
        self.request(reqwest::Method::POST, path, Some(body))
            .await?;
        Ok(())
    }

    async fn delete(&self, path: &str) -> Result<()> {
        self.request(reqwest::Method::DELETE, path, None).await?;
        Ok(())
    }
}

#[derive(Debug)]
struct UnauthorizedMarker;
impl std::fmt::Display for UnauthorizedMarker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr!(
            "トークンが無効です (401)",
            "Invalid token (401)",
            "令牌无效 (401)"
        ))
    }
}

/// 401 以外の失敗。表示は「GET /path: 403 Forbidden (50013 Missing Permissions)」。
/// 本文には CAPTCHA のトークンなどが入ることがあるので、表示（ログ）には code と message だけを出す
struct HttpError {
    status: u16,
    /// 「GET /path: 403 Forbidden」
    head: String,
    /// 返ってきた本文そのまま（理由の判定に使う。ログには出さない）
    body: String,
}
impl HttpError {
    fn json(&self) -> Value {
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

/// 招待のエラーは CAPTCHA の秘密値を含み得るため、状態と公開エラーコードだけを表示する。
fn invite_error_text(e: &anyhow::Error) -> String {
    let Some(h) = e.downcast_ref::<HttpError>() else {
        return tr!(
            "通信または認証に失敗しました。接続状態とログインを確認してください。",
            "Connection or authentication failed. Check your connection and login.",
            "连接或身份验证失败。请检查网络连接和登录状态。"
        )
        .into();
    };
    let body = h.json();
    if body.get("captcha_key").is_some() || body.get("captcha_sitekey").is_some() {
        return tr!("Discord が CAPTCHA 認証を求めています。公式の Discord アプリまたはブラウザーで招待を開いて認証してください。", "Discord requires CAPTCHA verification. Open the invite in the official Discord app or browser to complete it.", "Discord 要求 CAPTCHA 验证。请在官方 Discord 应用或浏览器中打开邀请并完成验证。").into();
    }
    let code = body["code"].as_u64();
    match (h.status, code) {
        (_, Some(10006)) => tr!("招待が無効か期限切れです。", "The invite is invalid or expired.", "邀请无效或已过期。").into(),
        (403, _) => tr!("サービスが参加を拒否しました。アカウントの認証状態やサーバーの参加制限を確認してください。", "The service rejected the join. Check account verification and server restrictions.", "服务拒绝加入。请检查账户验证状态和服务器限制。").into(),
        _ => match code {
            Some(code) => tr!("参加できませんでした（HTTP {}、エラーコード {}）。", "Couldn't join (HTTP {}, error code {}).", "无法加入（HTTP {}，错误代码 {}）。", h.status, code),
            None => tr!("参加できませんでした（HTTP {}）。", "Couldn't join (HTTP {}).", "无法加入（HTTP {}）。", h.status),
        },
    }
}

#[cfg(test)]
mod invite_error_tests {
    use super::*;

    #[test]
    fn captcha_is_identified_without_exposing_challenge_tokens() {
        let e = anyhow::Error::new(HttpError {
            status: 400,
            head: "POST /invites/test: 400".into(),
            body: r#"{"captcha_key":["captcha-required"],"captcha_rqtoken":"secret-value"}"#.into(),
        });
        let text = invite_error_text(&e);
        assert!(text.contains("CAPTCHA"));
        assert!(!text.contains("secret-value"));
    }
}

/// 送信・編集の失敗が「Discord に断られた（届いていない）」ものなら、その理由を利用者向けの言葉で返す。
/// 通信が途中で切れたなど、届いたか分からないときは None
pub fn compose_reject_reason(e: &anyhow::Error) -> Option<String> {
    let h = e.downcast_ref::<HttpError>()?;
    let body = h.json();
    let code = body["code"].as_u64().unwrap_or(0);
    let raw = body.to_string();
    Some(match (h.status, code) {
        (413, _) | (_, 40005) => tr!(
            "ファイルが大きすぎます",
            "The file is too large",
            "文件过大"
        )
        .into(),
        (_, 50035) if raw.contains("BASE_TYPE_MAX_LENGTH") || raw.contains("\"content\"") => {
            tr!("本文が長すぎます", "The message is too long", "正文过长").into()
        }
        (_, 50006) => tr!(
            "空のメッセージは送信できません",
            "Empty messages can't be sent",
            "无法发送空消息"
        )
        .into(),
        (_, 20016) => tr!(
            "低速モード中です。しばらく待ってから送ってください",
            "Slow mode is on. Wait a moment before sending",
            "慢速模式已开启。请稍候再发送"
        )
        .into(),
        (_, 50007) => tr!(
            "相手がDMを受け付けていません",
            "This user isn't accepting DMs",
            "对方不接受私信"
        )
        .into(),
        (403, _) | (_, 50013) | (_, 50001) => tr!(
            "このチャンネルで送信する権限がありません",
            "You don't have permission to send messages in this channel",
            "你没有在此频道发送消息的权限"
        )
        .into(),
        (s, _) if (400..500).contains(&s) && s != 429 => tr!(
            "Discord に拒否されました（{s}）",
            "Rejected by Discord ({s})",
            "被 Discord 拒绝（{s}）",
        ),
        _ => return None,
    })
}

fn is_forbidden(e: &anyhow::Error) -> bool {
    e.downcast_ref::<HttpError>()
        .is_some_and(|h| h.status == 403)
}

fn is_unauthorized(e: &anyhow::Error) -> bool {
    e.downcast_ref::<UnauthorizedMarker>().is_some()
}

/// サーバーごとのロールと、取得した時刻
type RoleCache = HashMap<String, (std::time::Instant, Vec<Role>)>;

/// サウンドボードの音の取得と、復号済みの音の置き場（同じ音を何度も取りに行かない）
#[derive(Clone)]
struct SoundCache {
    ctl: Arc<VoiceCtl>,
    /// CDN には認証情報を送らないので、API とは別の接続を使う
    http: reqwest::Client,
    decoded: Arc<Mutex<VecDeque<DecodedSound>>>,
    /// 取得中の音（連打で同じ音を何本も取りに行かない）
    loading: Arc<Mutex<HashSet<String>>>,
}

/// 音の ID と、復号した 48 kHz ステレオ
type DecodedSound = (String, Arc<Vec<f32>>);

/// 覚えておく音の数
const SOUND_CACHE: usize = 32;
/// 取りに行く音の大きさの上限（Discord の上限は 512 KB）
const SOUND_MAX_BYTES: usize = 1024 * 1024;

impl SoundCache {
    fn new(ctl: Arc<VoiceCtl>) -> Self {
        Self {
            ctl,
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap_or_default(),
            decoded: Default::default(),
            loading: Default::default(),
        }
    }

    fn cached(&self, id: &str) -> Option<Arc<Vec<f32>>> {
        let mut q = self.decoded.lock().unwrap();
        let i = q.iter().position(|(k, _)| k == id)?;
        let e = q.remove(i)?;
        let pcm = e.1.clone();
        q.push_back(e);
        Some(pcm)
    }

    fn play(&self, sound_id: String, volume: f32, tx: Tx) {
        if sound_id.is_empty()
            || sound_id.len() > 20
            || !sound_id.bytes().all(|b| b.is_ascii_digit())
        {
            return;
        }
        if let Some(pcm) = self.cached(&sound_id) {
            self.ctl.play_effect(&pcm, volume);
            return;
        }
        if !self.loading.lock().unwrap().insert(sound_id.clone()) {
            return;
        }
        let this = self.clone();
        let gen = self.ctl.call_generation();
        tokio::spawn(async move {
            let r = this.fetch(&sound_id).await;
            this.loading.lock().unwrap().remove(&sound_id);
            match r {
                Ok(pcm) => {
                    let pcm = Arc::new(pcm);
                    // 取りに行っている間に通話を抜けた・入り直したなら鳴らさない
                    this.ctl.play_effect_in(gen, &pcm, volume);
                    let mut q = this.decoded.lock().unwrap();
                    q.push_back((sound_id, pcm));
                    while q.len() > SOUND_CACHE {
                        q.pop_front();
                    }
                }
                Err(e) => {
                    eprintln!("サウンドボード {sound_id}: {e:#}");
                    tx.send(Event::Error(
                        tr!(
                            "サウンドボードの音を再生できませんでした",
                            "Couldn't play the soundboard sound",
                            "无法播放音效板的声音"
                        )
                        .into(),
                    ));
                }
            }
        });
    }

    async fn fetch(&self, sound_id: &str) -> Result<Vec<f32>> {
        let mut res = self
            .http
            .get(format!(
                "https://cdn.discordapp.com/soundboard-sounds/{sound_id}"
            ))
            .send()
            .await?
            .error_for_status()?;
        if res
            .content_length()
            .is_some_and(|n| n as usize > SOUND_MAX_BYTES)
        {
            anyhow::bail!("{}", tr!("大きすぎます", "Too large", "过大",));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = res.chunk().await? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > SOUND_MAX_BYTES {
                anyhow::bail!("{}", tr!("大きすぎます", "Too large", "过大",));
            }
        }
        tokio::task::spawn_blocking(move || crate::voice::decode_sound(bytes)).await?
    }
}

fn api_client(connect_timeout: Duration, read_timeout: Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) riscord/0.1")
        .connect_timeout(connect_timeout)
        // 全体の時間ではなく受信の無通信時間を制限し、大きな添付の送信を妨げない。
        .read_timeout(read_timeout)
        .build()?)
}

#[derive(Default)]
struct GuildLoads(HashMap<String, u64>);

impl GuildLoads {
    // Returns true only when a worker must be started.
    fn request(&mut self, guild: &str) -> bool {
        if let Some(revision) = self.0.get_mut(guild) {
            *revision = revision.wrapping_add(1);
            false
        } else {
            self.0.insert(guild.to_owned(), 0);
            true
        }
    }
    fn revision(&self, guild: &str) -> u64 {
        self.0.get(guild).copied().unwrap_or_default()
    }
    fn finish(&mut self, guild: &str, revision: u64) -> bool {
        if self.0.get(guild) == Some(&revision) {
            self.0.remove(guild);
            true
        } else {
            false
        }
    }
}

async fn run(
    token: String,
    service: crate::service::Service,
    status: MyPresence,
    tx: Tx,
    mut cmd_rx: UnboundedReceiver<Cmd>,
    ctl: Arc<VoiceCtl>,
) {
    let http = match api_client(Duration::from_secs(15), Duration::from_secs(30)) {
        Ok(http) => http,
        Err(e) => {
            eprintln!("通信の準備に失敗: {e:#}");
            return tx.send(Event::LoginFailed);
        }
    };
    let api = Api {
        base: service.api_base().into(),
        cdn: service.cdn(),
        http,
        token: token.clone(),
        roles: Default::default(),
        guild_perms: Default::default(),
        limits: Default::default(),
    };

    let me_id;
    match api.get::<User>("/users/@me").await {
        Ok(me) => {
            me_id = me.id.clone();
            tx.send(Event::Me(me))
        }
        Err(e) if is_unauthorized(&e) => return tx.send(Event::AuthFailed),
        Err(e) => {
            eprintln!("ログイン失敗: {e:#}");
            return tx.send(Event::LoginFailed);
        }
    }

    let status = Arc::new(Mutex::new(status));
    let (gw_tx, gw_rx) = unbounded_channel::<Value>();
    let (v_tx, v_rx) = unbounded_channel::<VoiceMsg>();
    // ゲートウェイのタスクが panic しても黙って消えないよう、捕まえて知らせる
    let gateway = {
        use futures_util::FutureExt;
        let tx = tx.clone();
        let task = gateway_loop(
            token,
            service.clone(),
            tx.clone(),
            gw_rx,
            status.clone(),
            v_tx.clone(),
        );
        tokio::spawn(async move {
            if std::panic::AssertUnwindSafe(task)
                .catch_unwind()
                .await
                .is_err()
            {
                tx.send(Status(tr!("切断", "Disconnected", "已断开").into()));
                tx.send(Event::Error(tr!(
                    "ゲートウェイの処理が異常終了しました。再起動してください",
                    "The gateway connection stopped unexpectedly. Please restart the app",
                    "网关连接意外停止。请重新启动应用",
                )));
            }
        })
    };
    let sounds = SoundCache::new(ctl.clone());
    tokio::spawn(voice_task(
        me_id.clone(),
        api.clone(),
        tx.clone(),
        gw_tx.clone(),
        v_tx.clone(),
        v_rx,
        ctl,
    ));

    tokio::spawn(load_lists(api.clone(), tx.clone(), me_id.clone()));

    // One worker per guild coalesces bursts and repeats if another request arrives
    // while the previous snapshot is in flight.
    let guild_loads = Arc::new(Mutex::new(GuildLoads::default()));
    while let Some(cmd) = cmd_rx.recv().await {
        if let Cmd::Shutdown = &cmd {
            break;
        }
        if let Cmd::ReloadLists = &cmd {
            tokio::spawn(load_lists(api.clone(), tx.clone(), me_id.clone()));
            continue;
        }
        if let Cmd::LoadGuildChannels(gid) = &cmd {
            if !guild_loads.lock().unwrap().request(gid) {
                continue;
            }
            let (api, tx, me, gid, loads) = (
                api.clone(),
                tx.clone(),
                me_id.clone(),
                gid.clone(),
                guild_loads.clone(),
            );
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let revision = loads.lock().unwrap().revision(&gid);
                    if let Err(e) = load_guild_channels(&api, &tx, &me, gid.clone()).await {
                        tx.send(Event::Error(format!("{e:#}")));
                    }
                    if loads.lock().unwrap().finish(&gid, revision) {
                        break;
                    }
                }
            });
            continue;
        }
        if let Cmd::SetActivity(on) = &cmd {
            let payload = {
                let mut p = status.lock().unwrap();
                p.activity = *on;
                presence_payload(&p)
            };
            let _ = gw_tx.send(payload);
            continue;
        }
        if let Cmd::SetStatus(s) = &cmd {
            let payload = {
                let mut p = status.lock().unwrap();
                p.status = s.clone();
                presence_payload(&p)
            };
            let _ = gw_tx.send(payload);
            continue;
        }
        if let Cmd::Gateway(v) = &cmd {
            let _ = gw_tx.send(v.clone());
            continue;
        }
        if let Cmd::PlaySound { sound_id, volume } = &cmd {
            sounds.play(sound_id.clone(), *volume, tx.clone());
            continue;
        }
        if let Cmd::SubscribeMembers {
            guild_id,
            channel_id,
            ranges,
        } = &cmd
        {
            let sub = member_subscription(guild_id, channel_id, ranges);
            if debug_typing() {
                eprintln!("[typing] send {sub}");
            }
            let _ = gw_tx.send(sub);
            continue;
        }
        let vmsg = match &cmd {
            Cmd::JoinVoice {
                guild_id,
                channel_id,
                ring,
            } => Some(VoiceMsg::Join {
                guild_id: guild_id.clone(),
                channel_id: channel_id.clone(),
                ring: *ring,
            }),
            Cmd::LeaveVoice => Some(VoiceMsg::Leave),
            Cmd::VoiceFlags => Some(VoiceMsg::Flags),
            Cmd::StartStream(quality) => {
                Some(VoiceMsg::Stream(crate::golive::Msg::Start(*quality)))
            }
            Cmd::StopStream => Some(VoiceMsg::Stream(crate::golive::Msg::Stop)),
            Cmd::WatchStream(key) => Some(VoiceMsg::Stream(crate::golive::Msg::Watch(key.clone()))),
            Cmd::StopWatching => Some(VoiceMsg::Stream(crate::golive::Msg::Unwatch)),
            _ => None,
        };
        if let Some(m) = vmsg {
            let _ = v_tx.send(m);
            continue;
        }
        let (api, tx) = (api.clone(), tx.clone());
        tokio::spawn(async move {
            let res = match cmd {
                Cmd::LoadGuildChannels(_) | Cmd::ReloadLists => {
                    unreachable!("handled before spawning")
                }
                Cmd::LoadMessages(cid) => match api
                    .get::<Vec<Message>>(&format!("/channels/{cid}/messages?limit={HISTORY_PAGE}"))
                    .await
                {
                    Ok(mut m) => {
                        m.reverse();
                        tx.send(Event::Messages(cid, m));
                        Ok(())
                    }
                    // 権限がないチャンネル：エラーではなく、そのチャンネルの画面にその旨を出す
                    Err(e) if is_forbidden(&e) => {
                        tx.send(Event::NoAccess(cid));
                        Ok(())
                    }
                    Err(e) => {
                        eprintln!("メッセージ取得失敗: {e:#}");
                        tx.send(Event::MessagesFailed(cid));
                        Ok(())
                    }
                },
                Cmd::LoadOlder { channel_id, before } => {
                    let r = api
                        .get::<Vec<Message>>(&format!(
                            "/channels/{channel_id}/messages?before={before}&limit={HISTORY_PAGE}"
                        ))
                        .await;
                    let messages = match &r {
                        Ok(m) => Some(m.iter().rev().cloned().collect()),
                        // 履歴を読む権限がない：取り直さず、ここまでとする
                        Err(e) if is_forbidden(e) => Some(Vec::new()),
                        Err(_) => None,
                    };
                    tx.send(Event::OlderMessages {
                        channel_id,
                        before,
                        messages,
                    });
                    match r {
                        Err(e) if !is_forbidden(&e) => Err(e),
                        _ => Ok(()),
                    }
                }
                Cmd::SubscribeMembers { .. }
                | Cmd::SetStatus(_)
                | Cmd::SetActivity(_)
                | Cmd::JoinVoice { .. }
                | Cmd::LeaveVoice
                | Cmd::Shutdown
                | Cmd::VoiceFlags
                | Cmd::Gateway(_)
                | Cmd::StartStream(_)
                | Cmd::StopStream
                | Cmd::WatchStream(_)
                | Cmd::StopWatching
                | Cmd::PlaySound { .. } => Ok(()),
                Cmd::Api { id, call } => {
                    let result = api.call(&call).await.map_err(|e| {
                        if matches!(call, rest::ApiCall::AcceptInvite(_)) {
                            invite_error_text(&e)
                        } else {
                            format!("{e:#}")
                        }
                    });
                    tx.send(Event::Api { id, call, result });
                    Ok(())
                }
                Cmd::Ack {
                    channel_id,
                    message_id,
                } => send_ack(&api, &tx, channel_id, message_id).await,
                Cmd::StopRinging(cid) => {
                    api.post(
                        &format!("/channels/{cid}/call/stop-ringing"),
                        &json!({ "recipients": null }),
                    )
                    .await
                }
                Cmd::UpdateProfile {
                    global_name,
                    pronouns,
                    bio,
                    avatar,
                } => {
                    let result =
                        update_profile(&api, &tx, global_name, pronouns, bio, avatar).await;
                    tx.send(Event::ProfileSaved(result));
                    Ok(())
                }
                Cmd::LoadProfile { user_id, guild_id } => {
                    let key = profile_key(&user_id, guild_id.as_deref());
                    let result = load_profile(&api, &user_id, guild_id.as_deref())
                        .await
                        .map_err(|e| format!("{e:#}"));
                    tx.send(Event::Profile { key, result });
                    Ok(())
                }
                Cmd::LoadSticker { id, format } => {
                    let r = load_sticker(&api.http, api.cdn, &id, format)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    tx.send(Event::Sticker(id, r));
                    Ok(())
                }
                Cmd::Send {
                    channel_id,
                    content,
                    reply_to,
                    files,
                    extra,
                } => {
                    'send: {
                        let path = format!("/channels/{channel_id}/messages");
                        // 分けた前半は順番どおりに届くよう、1 通ずつ待って送る
                        // i 通目で失敗したら、そこから後ろ（本文を含む）が届いていない残り
                        let unsent_from = |i: usize| {
                            let mut rest: Vec<&str> =
                                extra.before[i..].iter().map(String::as_str).collect();
                            rest.push(&content);
                            rest.join("\n")
                        };
                        for (i, part) in extra.before.iter().enumerate() {
                            let mut body =
                                json!({ "content": part, "nonce": nonce(), "tts": false });
                            if extra.flags != 0 {
                                body["flags"] = json!(extra.flags);
                            }
                            if let Some(am) = &extra.allowed_mentions {
                                body["allowed_mentions"] = am.clone();
                            }
                            if let Err(e) =
                                api.request(reqwest::Method::POST, &path, Some(&body)).await
                            {
                                eprintln!("分割送信失敗: {e:#}");
                                if i > 0 {
                                    tx.send(Event::ComposePartial {
                                        channel_id: channel_id.clone(),
                                        remaining: unsent_from(i),
                                    });
                                }
                                if let Some(reason) = compose_reject_reason(&e) {
                                    tx.send(Event::ComposeRejected {
                                        channel_id: channel_id.clone(),
                                        reason,
                                    });
                                }
                                tx.send(Event::ComposeResult {
                                    channel_id,
                                    result: Err(()),
                                });
                                break 'send;
                            }
                        }
                        let mut body =
                            json!({ "content": content, "nonce": nonce(), "tts": extra.tts });
                        if extra.flags != 0 {
                            body["flags"] = json!(extra.flags);
                        }
                        if let Some(am) = &extra.allowed_mentions {
                            body["allowed_mentions"] = am.clone();
                        }
                        if let Some(id) = reply_to {
                            body["message_reference"] =
                                json!({ "channel_id": channel_id, "message_id": id });
                        }
                        let response = if files.is_empty() {
                            api.request(reqwest::Method::POST, &path, Some(&body)).await
                        } else {
                            body["attachments"] = files
                                .iter()
                                .enumerate()
                                .map(|(i, (name, _))| json!({ "id": i, "filename": name }))
                                .collect();
                            let payload = body.to_string();
                            let files = shared_files(files);
                            api.request_with(reqwest::Method::POST, &path, true, |req| {
                                req.multipart(upload_form(&payload, &files))
                            })
                            .await
                        };
                        let result = match response {
                            Ok(response) => Ok(response.json::<Message>().await.ok()),
                            Err(e) => {
                                eprintln!("メッセージ送信失敗: {e:#}");
                                if !extra.before.is_empty() {
                                    tx.send(Event::ComposePartial {
                                        channel_id: channel_id.clone(),
                                        remaining: content.clone(),
                                    });
                                }
                                if let Some(reason) = compose_reject_reason(&e) {
                                    tx.send(Event::ComposeRejected {
                                        channel_id: channel_id.clone(),
                                        reason,
                                    });
                                }
                                Err(())
                            }
                        };
                        tx.send(Event::ComposeResult { channel_id, result });
                    }
                    Ok(())
                }
                Cmd::Edit {
                    channel_id,
                    id,
                    content,
                    files,
                } => {
                    let path = format!("/channels/{channel_id}/messages/{id}");
                    let response = if files.is_empty() {
                        api.request(
                            reqwest::Method::PATCH,
                            &path,
                            Some(&json!({ "content": content })),
                        )
                        .await
                    } else {
                        // 添付は足すだけ（attachments を書かなければ今の添付は残る）
                        let payload = json!({ "content": content }).to_string();
                        let files = shared_files(files);
                        api.request_with(reqwest::Method::PATCH, &path, true, |req| {
                            req.multipart(upload_form(&payload, &files))
                        })
                        .await
                    };
                    let result = match response {
                        Ok(response) => Ok(response.json::<Message>().await.ok()),
                        Err(e) => {
                            eprintln!("メッセージ編集失敗: {e:#}");
                            if let Some(reason) = compose_reject_reason(&e) {
                                tx.send(Event::ComposeRejected {
                                    channel_id: channel_id.clone(),
                                    reason,
                                });
                            }
                            Err(())
                        }
                    };
                    tx.send(Event::ComposeResult { channel_id, result });
                    Ok(())
                }
                Cmd::Delete { channel_id, id } => delete_message(&api, &tx, channel_id, id).await,
            };
            if let Err(e) = res {
                tx.send(Event::Error(format!("{e:#}")));
            }
        });
    }
    shutdown(&v_tx, &gw_tx, gateway).await;
}

/// ログアウト・終了の片付け。VC から抜ける op 4 を voice_task に送らせ、それを送ってからゲートウェイを閉じる。
/// gw_tx は voice_task と配信が持ったままなので、送り手が無くなるのを待つのではなく、閉じる合図を送る。
/// つながっていないときなどに止まらないよう、全体で SHUTDOWN_WAIT までしか待たない
async fn shutdown(
    v_tx: &UnboundedSender<VoiceMsg>,
    gw_tx: &UnboundedSender<Value>,
    gateway: tokio::task::JoinHandle<()>,
) {
    let deadline = tokio::time::Instant::now() + SHUTDOWN_WAIT;
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    if v_tx.send(VoiceMsg::Shutdown(done_tx)).is_ok() {
        let _ = tokio::time::timeout_at(deadline, done_rx).await;
    }
    let _ = gw_tx.send(crate::gateway::close_command());
    let abort = gateway.abort_handle();
    if tokio::time::timeout_at(deadline, gateway).await.is_err() {
        abort.abort();
    }
}

const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

async fn load_guild_channels(api: &Api, tx: &Tx, me: &str, gid: String) -> Result<()> {
    let channel_path = format!("/guilds/{gid}/channels");
    let role_path = format!("/guilds/{gid}/roles");
    let member_path = format!("/guilds/{gid}/members/{me}");
    let (channels, roles, member) = tokio::join!(
        api.get::<Vec<Channel>>(&channel_path),
        api.get::<Vec<Role>>(&role_path),
        api.get::<Member>(&member_path),
    );
    if !api.guild_perms.map.lock().unwrap().contains_key(&gid) {
        api.guild_perms.wait_first_load().await;
    }
    // 見る権限のないチャンネルは本家と同じく出さない（開くと 403 になる）。
    // 自分のロールが分からないときは絞らない（見えるはずのものを隠さないため）
    let filter = match (&roles, &member) {
        (Ok(roles), Ok(member)) => api.guild_perms.map.lock().unwrap().get(&gid).map(|owner| {
            let base = if *owner == u64::MAX {
                u64::MAX
            } else {
                model::base_permissions(&gid, roles, &member.roles)
            };
            (base, member.roles.clone())
        }),
        _ => None,
    };
    if let Ok(roles) = roles {
        api.store_roles(&gid, &roles);
        tx.send(Event::GuildRoles(gid.clone(), roles));
    }
    channels.map(|c| {
        let c = match filter {
            Some((base, my_roles)) => model::visible_channels(c, &gid, base, &my_roles, me),
            None => c,
        };
        tx.send(Event::GuildChannels(gid.clone(), c))
    })
}

async fn delete_message(api: &Api, tx: &Tx, channel_id: String, id: String) -> Result<()> {
    api.delete(&format!("/channels/{channel_id}/messages/{id}"))
        .await?;
    tx.send(Event::MessageDelete { channel_id, id });
    Ok(())
}

async fn send_ack(api: &Api, tx: &Tx, channel_id: String, message_id: String) -> Result<()> {
    let result = api
        .post(
            &format!("/channels/{channel_id}/messages/{message_id}/ack"),
            &json!({ "token": null }),
        )
        .await;
    if result.is_err() {
        tx.send(Event::AckFailed {
            channel_id,
            message_id,
        });
    } else {
        tx.send(Event::AckSucceeded {
            channel_id,
            message_id,
        });
    }
    result
}

async fn load_sticker(
    http: &reqwest::Client,
    cdn: crate::service::Cdn,
    id: &str,
    format: u8,
) -> Result<crate::sticker::Frames> {
    // 画像と同じく 16 MB まで（それ以上は読み切らずに諦める）
    const STICKER_MAX_BYTES: usize = 16 * 1024 * 1024;
    let mut r = http
        .get(crate::sticker::url(cdn, id, format))
        .send()
        .await?
        .error_for_status()?;
    if r.content_length()
        .is_some_and(|n| n > STICKER_MAX_BYTES as u64)
    {
        bail!("sticker too large");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        if chunk.len() > STICKER_MAX_BYTES - bytes.len() {
            bail!("sticker too large");
        }
        bytes.extend_from_slice(&chunk);
    }
    // 同時にデコードするのは 2 つまで（重いスタンプが並んでも、ほかの処理のスレッドを使い切らない）
    static DECODE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let _permit = DECODE.acquire().await?;
    tokio::task::spawn_blocking(move || crate::sticker::decode(format, &bytes)).await?
}

pub fn profile_key(user_id: &str, guild_id: Option<&str>) -> String {
    format!("{user_id}/{}", guild_id.unwrap_or("-"))
}

async fn load_profile(api: &Api, user_id: &str, guild_id: Option<&str>) -> Result<ProfileData> {
    let mut path = format!("/users/{user_id}/profile?with_mutual_guilds=false");
    if let Some(g) = guild_id {
        path += &format!("&guild_id={g}");
    }
    let v: Value = api.get(&path).await?;
    let str_of = |x: &Value| x.as_str().filter(|s| !s.is_empty()).map(String::from);
    let up = &v["user_profile"];
    let gp = &v["guild_member_profile"];
    let gm = &v["guild_member"];
    let mut p = ProfileData {
        bio: str_of(&gp["bio"])
            .or_else(|| str_of(&up["bio"]))
            .or_else(|| str_of(&v["user"]["bio"])),
        pronouns: str_of(&gp["pronouns"]).or_else(|| str_of(&up["pronouns"])),
        banner: str_of(&v["user"]["banner"]),
        accent_color: v["user"]["accent_color"]
            .as_u64()
            .or_else(|| up["accent_color"].as_u64())
            .map(|c| c as u32),
        nick: str_of(&gm["nick"]),
        joined_at: str_of(&gm["joined_at"]),
        roles: Vec::new(),
    };
    // ロール名と色はサーバーのロール一覧から引く（失敗しても無視）
    if let (Some(g), Some(ids)) = (guild_id, gm["roles"].as_array()) {
        let all = match api.cached_roles(g) {
            Some(r) => Ok(r),
            None => api
                .get::<Vec<Role>>(&format!("/guilds/{g}/roles"))
                .await
                .inspect(|r| api.store_roles(g, r)),
        };
        if let Ok(all) = all {
            let mut roles: Vec<(i64, String, u32)> = all
                .into_iter()
                .filter(|r| ids.iter().any(|id| id.as_str() == Some(r.id.as_str())))
                .map(|r| (r.position, r.name, r.color))
                .collect();
            roles.sort_by_key(|r| std::cmp::Reverse(r.0));
            p.roles = roles.into_iter().map(|(_, n, c)| (n, c)).collect();
        }
    }
    Ok(p)
}

/// 表示名・アバターは /users/@me、代名詞・自己紹介は /users/@me/profile で変える。
/// 表示名かアバターを変えたら、新しい自分の情報を Event::Me で送る
async fn update_profile(
    api: &Api,
    tx: &Tx,
    global_name: Option<String>,
    pronouns: Option<String>,
    bio: Option<String>,
    avatar: Option<Option<String>>,
) -> std::result::Result<(), String> {
    let mut user = serde_json::Map::new();
    if let Some(n) = global_name {
        user.insert(
            "global_name".into(),
            if n.is_empty() {
                Value::Null
            } else {
                Value::String(n)
            },
        );
    }
    if let Some(a) = avatar {
        user.insert("avatar".into(), a.map_or(Value::Null, Value::String));
    }
    if !user.is_empty() {
        let r = api
            .request(
                reqwest::Method::PATCH,
                "/users/@me",
                Some(&Value::Object(user)),
            )
            .await
            .map_err(|e| profile_error_text(&e))?;
        if let Ok(u) = r.json::<User>().await {
            tx.send(Event::Me(u));
        }
    }
    let mut profile = serde_json::Map::new();
    if let Some(p) = pronouns {
        profile.insert("pronouns".into(), Value::String(p));
    }
    if let Some(b) = bio {
        profile.insert("bio".into(), Value::String(b));
    }
    if !profile.is_empty() {
        api.request(
            reqwest::Method::PATCH,
            "/users/@me/profile",
            Some(&Value::Object(profile)),
        )
        .await
        .map_err(|e| profile_error_text(&e))?;
    }
    Ok(())
}

/// プロフィールの保存に失敗した理由（利用者向け）
pub fn profile_error_text(e: &anyhow::Error) -> String {
    eprintln!("プロフィール保存失敗: {e:#}");
    let Some(h) = e.downcast_ref::<HttpError>() else {
        return tr!(
            "保存できませんでした。通信状態を確認してください",
            "Couldn't save. Check your connection",
            "无法保存。请检查网络连接"
        )
        .into();
    };
    let t = &h.body;
    if t.contains("captcha_key") {
        tr!(
            "Discord が確認（CAPTCHA）を求めました。この変更は公式アプリで行ってください",
            "Discord asked for verification (CAPTCHA). Please make this change in the official app",
            "Discord 要求验证（CAPTCHA）。请在官方应用中进行此更改"
        )
        .into()
    } else if t.contains("AVATAR_RATE_LIMIT") || t.contains("too fast") {
        tr!(
            "アバターの変更が多すぎます。しばらく待ってから試してください",
            "Too many avatar changes. Wait a while and try again",
            "更换头像过于频繁。请稍后再试"
        )
        .into()
    } else if t.contains("PASSWORD") {
        tr!(
            "パスワードの確認が必要な変更です。公式アプリで行ってください",
            "This change requires password confirmation. Please make it in the official app",
            "此更改需要确认密码。请在官方应用中进行"
        )
        .into()
    } else if t.contains("50035") {
        tr!(
            "入力内容を受け付けてもらえませんでした。使えない言葉や長さを確認してください",
            "The input was rejected. Check for disallowed words or length",
            "输入内容未被接受。请检查是否含有禁用词或长度是否超限"
        )
        .into()
    } else {
        tr!(
            "保存できませんでした（{}）",
            "Couldn't save ({})",
            "无法保存（{}）",
            h.status
        )
    }
}

/// 送り直しのたびに作るので、中身は Bytes（複製せず参照を数えるだけ）で受け取る
fn upload_form(payload: &str, files: &[(String, bytes::Bytes)]) -> reqwest::multipart::Form {
    let mut form = reqwest::multipart::Form::new().text("payload_json", payload.to_string());
    for (i, (name, data)) in files.iter().enumerate() {
        let len = data.len() as u64;
        form = form.part(
            format!("files[{i}]"),
            reqwest::multipart::Part::stream_with_length(reqwest::Body::from(data.clone()), len)
                .file_name(name.clone()),
        );
    }
    form
}

fn shared_files(files: Vec<(String, Vec<u8>)>) -> Vec<(String, bytes::Bytes)> {
    files
        .into_iter()
        .map(|(name, data)| (name, bytes::Bytes::from(data)))
        .collect()
}

fn nonce() -> String {
    const EPOCH: u64 = 1_420_070_400_000;
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    // 時計が 2015 年より前にずれていても桁あふれさせない
    (ms.saturating_sub(EPOCH) << 22).to_string()
}

fn presence_payload(p: &MyPresence) -> Value {
    json!({ "op": 3, "d": presence_data(p) })
}

/// 接続時（identify）と変更時（op 3）に送る自分の見え方
fn presence_data(p: &MyPresence) -> Value {
    // 経過時間が「〜分間プレイ中」と出るよう、起動した時刻を開始時刻にする（再接続しても数え直さない）
    static STARTED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let start = *STARTED.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    });
    let activities = if p.activity {
        json!([{ "name": "Riscord", "type": 0, "timestamps": { "start": start } }])
    } else {
        json!([])
    };
    json!({ "status": p.status, "since": 0, "activities": activities, "afk": false })
}

/// 再開用の接続先に Hello まで行かずにこの回数続けて失敗したら、既定の接続先に戻す
const RESUME_URL_ATTEMPTS: u32 = 3;

async fn gateway_loop(
    token: String,
    service: crate::service::Service,
    tx: Tx,
    mut out: UnboundedReceiver<Value>,
    status: Arc<Mutex<MyPresence>>,
    v_tx: UnboundedSender<VoiceMsg>,
) {
    let mut session = GatewaySession::default();
    // つながらなかった回数（Hello が届いたら数え直す）と、identify が READY まで行かなかった回数は別に数える。
    // 一緒に数えると、しばらくオフラインだったあとの再開失敗（op 9）で一からのログインまで何分も待ってしまう
    let mut conn_failures: u32 = 0;
    let mut identify_failures: u32 = 0;
    // 再開用の接続先（resume_gateway_url）に、Hello まで行かずに続けて失敗した回数
    let mut resume_url_failures: u32 = 0;
    loop {
        let mut ready = false;
        let mut hello = false;
        // 今回は再開ではなく identify を送る接続か
        let identifying = session.resumable().is_none();
        let via_resume_url = !identifying && session.resume_url.is_some();
        let end = gateway_once(
            &service,
            &token,
            &tx,
            &mut out,
            &status,
            &v_tx,
            &mut session,
            &mut ready,
            &mut hello,
        )
        .await
        .unwrap_or_else(|e| {
            eprintln!("ゲートウェイ切断: {e:#}");
            GatewayEnd::Resume
        });
        // 画面側が閉じた（ログアウト・終了）ならつなぎ直さない
        if session.closing || out.is_closed() {
            return;
        }
        // Discord まで届いた（Hello を受けた）なら、つなぎ直しの待ち時間を最初に戻す
        if hello {
            conn_failures = 0;
            resume_url_failures = 0;
        } else if via_resume_url {
            // 再開用の接続先がなくなった（長いスリープの間にノードが外れたなど）なら、既定の接続先で再開する。
            // そこで再開できなければ op 9 が届き、一からログインし直す
            resume_url_failures += 1;
            if resume_url_failures >= RESUME_URL_ATTEMPTS {
                eprintln!("再開用の接続先につながらないので、既定の接続先に戻します");
                session.resume_url = None;
                resume_url_failures = 0;
            }
        }
        // ログインできた（READY / RESUMED まで行った）なら、identify の待ち時間を最初に戻す
        if ready {
            identify_failures = 0;
        }
        // identify を送ったのに READY まで行かずに切れた（identify は 1 日の回数に上限がある）
        let identify_failed = identifying && hello && !ready;
        let wait = match end {
            GatewayEnd::Fatal(msg) => {
                tx.send(Status(tr!("エラー: {msg}", "Error: {msg}", "错误：{msg}",)));
                return;
            }
            // 再開できないと言われたら一からログインし直す。最低 1〜5 秒、失敗が続けばもっと待つ
            GatewayEnd::Reidentify => {
                session.reset_keeping_unsent();
                identify_failures = identify_failures.saturating_add(1);
                reidentify_delay(identify_failures - 1)
            }
            GatewayEnd::Resume if identify_failed => {
                identify_failures = identify_failures.saturating_add(1);
                reidentify_delay(identify_failures - 1)
            }
            GatewayEnd::Resume => reconnect_delay(conn_failures),
        };
        conn_failures = conn_failures.saturating_add(1);
        tx.send(Status(tr!(
            "接続が切れました。{}秒後に再接続します…",
            "Disconnected. Reconnecting in {} seconds…",
            "连接已断开。{} 秒后重新连接…",
            wait.as_secs().max(1)
        )));
        // 待っている間に届いたコマンドも受け取った時刻つきで溜める（古い VC の参加を後から送らないように）
        if session
            .queue_while(&mut out, tokio::time::sleep(wait))
            .await
            .is_none()
        {
            return;
        }
    }
}

use crate::gateway::GatewaySession;

/// 1回の接続がどう終わったか
#[derive(Debug, PartialEq)]
enum GatewayEnd {
    /// 通信が切れた・Discord から再接続を頼まれた: 途中から再開する
    Resume,
    /// 再開できない: 一からログインし直す
    Reidentify,
    /// つなぎ直しても無駄（トークン無効など）。理由（利用者向け）
    Fatal(String),
}

/// 再接続までの待ち時間。1, 2, 4 … 秒と延ばして 60 秒で止め、同時に大勢がつなぎ直さないよう少しずらす
fn reconnect_delay(failures: u32) -> Duration {
    let secs = (1u64 << failures.min(6)).min(60);
    Duration::from_millis(secs * 1000 + rand::random::<u64>() % 1000)
}

/// 一からログインし直すまでの待ち時間。Discord の推奨どおり最低 1〜5 秒待ち、
/// READY まで届かない失敗が続くほど長く待つ（identify は 1 日 1000 回を超えるとトークンが無効にされる）。
/// 最長 5 分なので、失敗が続いても 1 日 300 回ほどに収まる
fn reidentify_delay(failures: u32) -> Duration {
    let floor = 1000 + rand::random::<u64>() % 4000;
    let backoff = (1u64 << failures.min(9)).min(300) * 1000 + rand::random::<u64>() % 1000;
    Duration::from_millis(floor.max(backoff))
}

/// 切断コードごとの扱い（https://discord.com/developers/docs/topics/opcodes-and-status-codes）
fn close_action(code: u16) -> GatewayEnd {
    match crate::gateway::close_action(code) {
        crate::gateway::CloseAction::Fatal if code == 4004 => GatewayEnd::Fatal(
            tr!(
                "トークンが無効です。ログインし直してください。",
                "Your token is invalid. Please log in again.",
                "令牌无效。请重新登录。"
            )
            .into(),
        ),
        crate::gateway::CloseAction::Fatal => GatewayEnd::Fatal(tr!(
            "Discord に接続を断られました（{code}）。再接続を止めました。",
            "Discord refused the connection ({code}). Stopped reconnecting.",
            "Discord 拒绝了连接（{code}）。已停止重新连接。",
        )),
        // 連番が合わない・セッションの期限切れ: 再開はできない
        crate::gateway::CloseAction::Reidentify => GatewayEnd::Reidentify,
        crate::gateway::CloseAction::Resume => GatewayEnd::Resume,
    }
}

use Event::Status;

#[allow(clippy::too_many_arguments)]
async fn gateway_once(
    service: &crate::service::Service,
    token: &str,
    tx: &Tx,
    out: &mut UnboundedReceiver<Value>,
    status: &Mutex<MyPresence>,
    v_tx: &UnboundedSender<VoiceMsg>,
    session: &mut GatewaySession,
    ready: &mut bool,
    hello: &mut bool,
) -> Result<GatewayEnd> {
    let url = service.gateway_url();
    let fluxer = service.is_fluxer();
    gateway_once_at(
        &url, fluxer, token, tx, out, status, v_tx, session, ready, hello,
    )
    .await
}

/// gateway = 最初につなぐ所（テストでは手元のサーバー）
#[allow(clippy::too_many_arguments)]
async fn gateway_once_at(
    gateway: &str,
    fluxer: bool,
    token: &str,
    tx: &Tx,
    out: &mut UnboundedReceiver<Value>,
    status: &Mutex<MyPresence>,
    v_tx: &UnboundedSender<VoiceMsg>,
    session: &mut GatewaySession,
    ready: &mut bool,
    hello: &mut bool,
) -> Result<GatewayEnd> {
    // 再開できるときは READY で教わった接続先へ（同じ接続の設定を付ける）
    let resume = session.resumable().map(|(id, seq)| (id.to_owned(), seq));
    let url = match (&resume, &session.resume_url) {
        (Some(_), Some(base)) => format!(
            "{}/?{}",
            base.trim_end_matches('/'),
            gateway.split_once('?').map_or("", |q| q.1)
        ),
        _ => gateway.to_string(),
    };
    // つながるまで（最長で 1 分ほど）の間に届いたコマンドも、受け取った時刻つきで溜めておく
    let Some(connection) = session
        .queue_while(out, crate::gateway::connect_and_hello(&url))
        .await
    else {
        // ログアウトで閉じるよう頼まれた
        return Ok(GatewayEnd::Resume);
    };
    let (mut ws, inflater, period) = match connection {
        Ok(connection) => connection,
        Err(error) => {
            if let Some(crate::gateway::GatewayClosed(code)) = error.downcast_ref() {
                if *code == 4004 {
                    tx.send(Event::AuthFailed);
                }
                return Ok(close_action(*code));
            }
            return Err(error);
        }
    };
    *hello = true;
    // Fluxer へは Discord の形のコマンドを直して送る
    session.outgoing = if fluxer { Some(fluxer::outgoing) } else { None };
    let first = match &resume {
        // 途中から再開する（切れていた間のイベントは Discord が送り直す）
        Some((id, seq)) => {
            json!({ "op": 6, "d": { "token": token, "session_id": id, "seq": seq } })
        }
        None if fluxer => json!({
            "op": 2,
            "d": fluxer::identify(token, &status.lock().unwrap().status),
        }),
        None => json!({
            "op": 2,
            "d": {
                "token": token,
                "properties": identify_properties(),
                "presence": presence_data(&status.lock().unwrap()),
                "compress": false
            }
        }),
    };
    // ここはまだハートビートの見張りの外なので、詰まったときに数分待たないよう期限を付ける
    crate::gateway::send_timed(&mut ws, WsMsg::Text(first.to_string().into())).await?;

    // コマンド（VC の参加・購読など）は READY / RESUMED のあとに送る。identify の前後に送ると、
    // 認証前として切られたり（4003）、再開の再送より前に古い状態で上書きしたりするため
    let end = crate::gateway::run_session(ws, inflater, period, session, out, true, |frame| {
        let t = frame.t.as_str().unwrap_or("");
        match t {
            "READY" => {
                *ready = true;
                tx.send(Event::GatewayReady);
                // 一からログインし直した: 前のセッションの VC の接続は無くなっている
                #[derive(serde::Deserialize)]
                struct ReadySession {
                    session_id: Option<String>,
                }
                let session_id = frame
                    .d
                    .as_deref()
                    .and_then(|d| serde_json::from_str::<ReadySession>(d.get()).ok())
                    .and_then(|r| r.session_id);
                let _ = v_tx.send(VoiceMsg::Ready(session_id));
            }
            "RESUMED" => {
                *ready = true;
                tx.send(Status(STATUS_CONNECTED.into()));
            }
            "TYPING_START" if debug_typing() => {
                eprintln!(
                    "[typing] gateway TYPING_START {}",
                    frame.d.as_deref().map_or("", |d| d.get())
                );
            }
            _ => {}
        }
        // Fluxer のイベントは Discord の形に直してから渡す
        if fluxer && handles(t) {
            let mut d = frame
                .d
                .as_deref()
                .and_then(|d| serde_json::from_str::<Value>(d.get()).ok())
                .unwrap_or_default();
            fluxer::incoming(t, &mut d);
            return dispatch(t, d, tx, v_tx);
        }
        dispatch_raw(t, frame.d.as_deref(), tx, v_tx);
    })
    .await?;
    Ok(match end {
        crate::gateway::SessionEnd::Resume => GatewayEnd::Resume,
        crate::gateway::SessionEnd::Reidentify => GatewayEnd::Reidentify,
        crate::gateway::SessionEnd::Closed(code) => {
            if code == 4004 {
                tx.send(Event::AuthFailed);
            }
            close_action(code)
        }
    })
}

/// ディスパッチ (op 0) を種類 t と本体 d に分ける。
/// READY などは数MBになるので、d は複製せず取り出す（受信時は dispatch_raw を使う。テストで Value から呼ぶ用）
#[cfg(test)]
fn split_payload(mut v: Value) -> (String, Value) {
    let d = v.get_mut("d").map(Value::take).unwrap_or_default();
    (v["t"].as_str().unwrap_or("").to_string(), d)
}

/// dispatch が扱う種類。dispatch に種類を足したらここにも足す
fn handles(t: &str) -> bool {
    matches!(
        t,
        "READY"
            | "READY_SUPPLEMENTAL"
            | "SESSIONS_REPLACE"
            | "GUILD_MEMBERS_CHUNK"
            | "GUILD_MEMBER_LIST_UPDATE"
            | "PRESENCE_UPDATE"
            | "VOICE_STATE_UPDATE"
            | "VOICE_SERVER_UPDATE"
            | "STREAM_CREATE"
            | "STREAM_UPDATE"
            | "STREAM_SERVER_UPDATE"
            | "STREAM_DELETE"
            | "CALL_CREATE"
            | "CALL_UPDATE"
            | "CALL_DELETE"
            | "MESSAGE_CREATE"
            | "MESSAGE_UPDATE"
            | "MESSAGE_DELETE"
    ) || rest::FORWARDED_EVENTS.contains(&t)
}

/// READY のうち dispatch が読む所（サーバーの id・voice_states と presences）。残りは読み飛ばす
#[derive(serde::Deserialize)]
struct ReadyGuild {
    #[serde(default)]
    id: Value,
    /// オーナー・メンバー数（StaffTag・ServerDetails などの同梱プラグイン用）
    #[serde(default)]
    owner_id: Value,
    #[serde(default)]
    member_count: Value,
    #[serde(default)]
    properties: Value,
    #[serde(default)]
    joined_at: Value,
    #[serde(default)]
    voice_states: Value,
    #[serde(default)]
    emojis: Value,
    /// チャンネル・スレッドの ID だけ（read_state のチャンネルがどのサーバーのものか知るため）
    #[serde(default)]
    channels: Vec<ReadyChannel>,
    /// 参加中のスレッド（中身ごと。画面のスレッド一覧に使う）
    #[serde(default)]
    threads: Vec<Value>,
    /// 古い形の READY では、自分のメンバー情報がここに入る
    #[serde(default)]
    members: Vec<ReadyMember>,
}

/// READY のチャンネル。ID と、最新のメッセージ ID（起動前に届いた新着を未読にするため）
#[derive(serde::Deserialize)]
struct ReadyChannel {
    #[serde(default)]
    id: Value,
    #[serde(default)]
    last_message_id: Value,
}

#[derive(serde::Deserialize)]
struct IdOnly {
    #[serde(default)]
    id: Value,
}

/// 自分のメンバー情報（ロールでのメンションを見分けるため）
#[derive(serde::Deserialize)]
struct ReadyMember {
    #[serde(default)]
    user_id: Value,
    #[serde(default)]
    user: Option<IdOnly>,
    #[serde(default)]
    roles: Vec<Value>,
    #[serde(default)]
    communication_disabled_until: Value,
}

impl ReadyMember {
    fn is(&self, me: &Value) -> bool {
        !me.is_null() && (&self.user_id == me || self.user.as_ref().is_some_and(|u| &u.id == me))
    }
}

#[derive(serde::Deserialize)]
struct Ready {
    #[serde(default)]
    guilds: Vec<ReadyGuild>,
    #[serde(default)]
    presences: Value,
    #[serde(default)]
    user_guild_settings: Value,
    #[serde(default)]
    read_state: Value,
    #[serde(default)]
    relationships: Value,
    #[serde(default)]
    user_settings_proto: Value,
    #[serde(default)]
    user: Option<IdOnly>,
    /// guilds と同じ順に、そのサーバーでの自分のメンバー情報
    #[serde(default)]
    merged_members: Vec<Vec<ReadyMember>>,
    /// DM。ID と最新のメッセージ ID だけ使う
    #[serde(default)]
    private_channels: Vec<ReadyChannel>,
    /// スラッシュコマンドの実行で送る（結果のイベントがこのセッションに届く）
    #[serde(default)]
    session_id: Value,
}

/// 文字列のままの d を、使う種類のときだけ解析して dispatch に渡す
fn dispatch_raw(
    t: &str,
    d: Option<&serde_json::value::RawValue>,
    tx: &Tx,
    v_tx: &UnboundedSender<VoiceMsg>,
) {
    if !handles(t) {
        return;
    }
    let Some(raw) = d else {
        return dispatch(t, Value::Null, tx, v_tx);
    };
    if t == "READY" {
        // READY はサーバーのチャンネル・ロールなどで大きいので、使う所だけの小さい形にしてから渡す。
        // 想定外の形なら従来どおり全体を解析する
        if let Ok(r) = serde_json::from_str::<Ready>(raw.get()) {
            let me = r.user.map(|u| u.id).unwrap_or_default();
            // 自分のメンバー情報だけ残す（dispatch がロールを読む）
            let member = |m: &ReadyMember| json!({ "user_id": me, "roles": m.roles, "communication_disabled_until": m.communication_disabled_until });
            let merged: Vec<Value> = r
                .merged_members
                .iter()
                .map(|ms| Value::Array(ms.iter().filter(|m| m.is(&me)).map(member).collect()))
                .collect();
            let ids = |v: &[ReadyChannel]| {
                v.iter()
                    .map(|c| json!({ "id": c.id, "last_message_id": c.last_message_id }))
                    .collect::<Vec<_>>()
            };
            let guilds = r
                .guilds
                .into_iter()
                .map(|g| {
                    let members: Vec<Value> = g.members.iter().filter(|m| m.is(&me)).map(member).collect();
                    json!({ "id": g.id, "voice_states": g.voice_states, "emojis": g.emojis, "channels": ids(&g.channels), "threads": g.threads, "members": members,
                        "owner_id": if g.owner_id.is_null() { g.properties["owner_id"].clone() } else { g.owner_id },
                        "member_count": g.member_count, "joined_at": g.joined_at,
                        "created": g.properties["id"].clone(), "description": g.properties["description"].clone(),
                        "nsfw_level": g.properties["nsfw_level"].clone(), "premium_tier": g.properties["premium_tier"].clone(),
                        "verification_level": g.properties["verification_level"].clone() })
                })
                .collect::<Vec<_>>();
            return dispatch(
                t,
                json!({
                    "guilds": guilds,
                    "presences": r.presences,
                    "user_guild_settings": r.user_guild_settings,
                    "read_state": r.read_state,
                    "relationships": r.relationships,
                    "user_settings_proto": r.user_settings_proto,
                    "user": { "id": me },
                    "merged_members": merged,
                    "private_channels": ids(&r.private_channels),
                    "session_id": r.session_id,
                }),
                tx,
                v_tx,
            );
        }
    }
    if let Ok(d) = serde_json::from_str::<Value>(raw.get()) {
        dispatch(t, d, tx, v_tx);
    }
}

fn parse_presence(v: &Value) -> Option<(String, Presence)> {
    let id = v["user_id"]
        .as_str()
        .or_else(|| v["user"]["id"].as_str())?
        .to_string();
    let status = v["status"].as_str().unwrap_or("offline").to_string();
    Some((
        id,
        Presence {
            status,
            activity: activity_text(&v["activities"]),
            platforms: platforms(&v["client_status"]),
            spotify: spotify(&v["activities"]),
        },
    ))
}

/// カスタムステータスを優先し、なければ最初のアクティビティを文にする
/// client_status から使っている端末のビット
fn platforms(cs: &Value) -> u8 {
    let mut p = 0;
    if cs["desktop"].is_string() {
        p |= 1;
    }
    if cs["mobile"].is_string() {
        p |= 2;
    }
    if cs["web"].is_string() {
        p |= 4;
    }
    p
}

/// Spotify で聴いている曲（曲名, アーティスト）
fn spotify(acts: &Value) -> Option<(String, String)> {
    let a = acts
        .as_array()?
        .iter()
        .find(|a| a["type"] == 2 && a["name"] == "Spotify")?;
    Some((
        a["details"].as_str()?.to_owned(),
        a["state"].as_str().unwrap_or("").to_owned(),
    ))
}

fn activity_text(acts: &Value) -> Option<String> {
    let acts = acts.as_array()?;
    if let Some(c) = acts.iter().find(|a| a["type"] == 4) {
        let emoji = c["emoji"]["name"]
            .as_str()
            .filter(|_| c["emoji"]["id"].is_null())
            .unwrap_or("");
        let state = c["state"].as_str().unwrap_or("");
        let text = format!("{emoji} {state}").trim().to_string();
        if !text.is_empty() {
            return Some(text);
        }
    }
    let a = acts.iter().find(|a| a["type"] != 4)?;
    let name = a["name"].as_str()?;
    Some(match a["type"].as_u64() {
        Some(1) => tr!("配信中: {name}", "Streaming: {name}", "正在直播：{name}",),
        Some(2) => match a["details"].as_str() {
            Some(song) => tr!(
                "{name} を再生中: {song}",
                "Listening to {name}: {song}",
                "正在收听 {name}：{song}",
            ),
            None => tr!("{name} を再生中", "Listening to {name}", "正在收听 {name}",),
        },
        Some(3) => tr!("視聴中: {name}", "Watching: {name}", "正在观看：{name}",),
        Some(5) => tr!("参戦中: {name}", "Competing in: {name}", "正在参加：{name}",),
        _ => tr!("プレイ中: {name}", "Playing: {name}", "正在玩：{name}",),
    })
}

fn dispatch(t: &str, mut d: Value, tx: &Tx, v_tx: &UnboundedSender<VoiceMsg>) {
    match t {
        // 自分のセッション一覧。"all" が Discord がまとめた自分の見え方（ほかの人に見えている状態とアクティビティ）
        "SESSIONS_REPLACE" => {
            let list = d.as_array().map(Vec::as_slice).unwrap_or_default();
            if let Some(s) = list
                .iter()
                .find(|s| s["session_id"] == "all")
                .or(list.first())
            {
                let status = s["status"].as_str().unwrap_or("online").to_string();
                tx.send(Event::OwnPresence(Presence {
                    status,
                    activity: activity_text(&s["activities"]),
                    ..Default::default()
                }));
            }
        }
        "READY" => {
            tx.send(Status(STATUS_CONNECTED.into()));
            let info: Vec<Value> = d["guilds"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|g| {
                    // ユーザーの READY では、サーバーの設定は properties の中に入っている
                    let prop = |k: &str| {
                        if g[k].is_null() {
                            g["properties"][k].clone()
                        } else {
                            g[k].clone()
                        }
                    };
                    json!({
                        "id": g["id"], "owner_id": prop("owner_id"), "member_count": g["member_count"],
                        "joined_at": g["joined_at"], "description": prop("description"),
                        "nsfw_level": prop("nsfw_level"), "premium_tier": prop("premium_tier"),
                        "verification_level": prop("verification_level"),
                        "default_message_notifications": prop("default_message_notifications"),
                    })
                })
                .collect();
            tx.send(Event::Gateway {
                t: "RISCORD_GUILD_INFO".into(),
                d: Value::Array(info),
            });
            let mut vs = Vec::new();
            for g in d["guilds"].as_array().into_iter().flatten() {
                let gid = g["id"].as_str();
                vs.extend(
                    g["voice_states"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| VoiceState::parse(v, gid)),
                );
            }
            if !vs.is_empty() {
                tx.send(Event::VoiceStates(vs));
            }
            // カスタム絵文字（ピッカーと :名前: の変換に使う）
            let mut emojis = Vec::new();
            for g in d
                .get_mut("guilds")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                let Some(gid) = g["id"].as_str().map(String::from) else {
                    continue;
                };
                let Some(list) = g.get_mut("emojis").map(Value::take) else {
                    continue;
                };
                if let Ok(list) = serde_json::from_value::<Vec<model::Emoji>>(list) {
                    emojis.push((gid, list));
                }
            }
            if emojis.iter().any(|(_, l)| !l.is_empty()) {
                tx.send(Event::GuildEmojis(emojis));
            }
            let list: Vec<_> = d["presences"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(parse_presence)
                .collect();
            if !list.is_empty() {
                tx.send(Event::Presences(list));
            }
            let mut extra = serde_json::Map::new();
            let me = &d["user"]["id"];
            let is_me =
                |m: &Value| !me.is_null() && (&m["user_id"] == me || &m["user"]["id"] == me);
            let (mut my_roles, mut channel_guild, mut threads) = (
                serde_json::Map::new(),
                serde_json::Map::new(),
                serde_json::Map::new(),
            );
            let mut my_timeout = serde_json::Map::new();
            // チャンネル（サーバー・DM）ごとの最新のメッセージ ID と、DM の ID
            let mut channel_last = serde_json::Map::new();
            let mut dm_ids = Vec::new();
            for c in d["private_channels"].as_array().into_iter().flatten() {
                if let Some(cid) = c["id"].as_str() {
                    dm_ids.push(Value::from(cid));
                    if c["last_message_id"].is_string() {
                        channel_last.insert(cid.into(), c["last_message_id"].clone());
                    }
                }
            }
            for (i, g) in d["guilds"].as_array().into_iter().flatten().enumerate() {
                let Some(gid) = g["id"].as_str() else {
                    continue;
                };
                let merged = d["merged_members"][i].as_array().into_iter().flatten();
                if let Some(m) = merged
                    .chain(g["members"].as_array().into_iter().flatten())
                    .find(|m| is_me(m))
                {
                    my_roles.insert(gid.into(), m["roles"].clone());
                    if m["communication_disabled_until"].is_string() {
                        my_timeout.insert(gid.into(), m["communication_disabled_until"].clone());
                    }
                }
                for c in g["channels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .chain(g["threads"].as_array().into_iter().flatten())
                {
                    if let Some(cid) = c["id"].as_str() {
                        channel_guild.insert(cid.into(), gid.into());
                        if c["last_message_id"].is_string() {
                            channel_last.insert(cid.into(), c["last_message_id"].clone());
                        }
                    }
                }
                if g["threads"].as_array().is_some_and(|t| !t.is_empty()) {
                    threads.insert(gid.into(), g["threads"].clone());
                }
            }
            if !my_roles.is_empty() {
                extra.insert("my_roles".into(), Value::Object(my_roles));
            }
            if !my_timeout.is_empty() {
                extra.insert("my_timeout".into(), Value::Object(my_timeout));
            }
            extra.insert("channel_last".into(), Value::Object(channel_last));
            extra.insert("dm_ids".into(), Value::Array(dm_ids));
            if !channel_guild.is_empty() {
                extra.insert("channel_guild".into(), Value::Object(channel_guild));
            }
            if !threads.is_empty() {
                extra.insert("threads".into(), Value::Object(threads));
            }
            if let Some(sid) = d["session_id"].as_str() {
                extra.insert("session_id".into(), sid.into());
            }
            for k in [
                "user_guild_settings",
                "read_state",
                "relationships",
                "user_settings_proto",
            ] {
                if let Some(v) = d.get_mut(k).map(Value::take).filter(|v| !v.is_null()) {
                    extra.insert(k.into(), v);
                }
            }
            if !extra.is_empty() {
                tx.send(Event::ReadyExtra(Value::Object(extra)));
            }
        }
        "READY_SUPPLEMENTAL" => {
            let mp = &d["merged_presences"];
            let friends = mp["friends"].as_array().into_iter().flatten();
            let guilds = mp["guilds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|g| g.as_array())
                .flatten();
            let list: Vec<_> = friends.chain(guilds).filter_map(parse_presence).collect();
            tx.send(Event::Presences(list));
        }
        "GUILD_MEMBERS_CHUNK" => {
            if let Some(gid) = d["guild_id"].as_str().map(String::from) {
                // 1000人分の塊を複製せずにそのまま変換する
                let members = d.get_mut("members").map(Value::take).unwrap_or_default();
                if let Ok(members) = serde_json::from_value::<Vec<Member>>(members) {
                    tx.send(Event::GuildMembers(gid, members));
                }
                if let Some(presences) = d["presences"].as_array() {
                    tx.send_lazy(Event::Presences(
                        presences.iter().filter_map(parse_presence).collect(),
                    ));
                }
            }
        }
        "GUILD_MEMBER_LIST_UPDATE" => {
            let Some(guild_id) = d["guild_id"].as_str().map(String::from) else {
                return;
            };
            let list_id = d["id"].as_str().unwrap_or("").to_string();
            let groups = d["groups"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|g| {
                    Some((
                        g["id"].as_str()?.to_string(),
                        g["count"].as_u64().unwrap_or(0) as u32,
                    ))
                })
                .collect();
            let mut members = Vec::new();
            let mut presences = Vec::new();
            let mut item = |v: &mut Value| -> Option<ListItem> {
                if let Some(g) = v.get("group") {
                    return Some(ListItem::Group(
                        g["id"].as_str()?.to_string(),
                        g["count"].as_u64().unwrap_or(0) as u32,
                    ));
                }
                let m = v.get_mut("member")?;
                if let Some(p) = m.get("presence").and_then(parse_presence) {
                    presences.push(p);
                }
                let member: Member = serde_json::from_value(m.take()).ok()?;
                let id = member.user.as_ref()?.id.clone();
                members.push(member);
                Some(ListItem::Member(id))
            };
            let range = |v: &Value| -> [u32; 2] {
                [
                    v[0].as_u64().unwrap_or(0) as u32,
                    v[1].as_u64().unwrap_or(0) as u32,
                ]
            };
            let mut ops = Vec::new();
            for op in d["ops"].as_array_mut().into_iter().flatten() {
                let index = op["index"].as_u64().unwrap_or(0) as usize;
                let parsed = match op["op"].as_str().unwrap_or("") {
                    "SYNC" => Some(ListOp::Sync {
                        range: range(&op["range"]),
                        items: op["items"]
                            .as_array_mut()
                            .into_iter()
                            .flatten()
                            .filter_map(&mut item)
                            .collect(),
                    }),
                    "INSERT" => item(&mut op["item"]).map(|item| ListOp::Insert { index, item }),
                    "UPDATE" => item(&mut op["item"]).map(|item| ListOp::Update { index, item }),
                    "DELETE" => Some(ListOp::Delete { index }),
                    "INVALIDATE" => Some(ListOp::Invalidate {
                        range: range(&op["range"]),
                    }),
                    _ => None,
                };
                ops.extend(parsed);
            }
            if !members.is_empty() {
                tx.send(Event::GuildMembers(guild_id.clone(), members));
            }
            if !presences.is_empty() {
                tx.send_lazy(Event::Presences(presences));
            }
            tx.send(Event::MemberList {
                guild_id,
                list_id,
                groups,
                ops,
            });
        }
        "PRESENCE_UPDATE" => {
            if let Some(p) = parse_presence(&d) {
                tx.send_lazy(Event::Presences(vec![p]));
            }
        }
        "VOICE_STATE_UPDATE" => {
            if let Some(v) = VoiceState::parse(&d, None) {
                tx.send(Event::VoiceStates(vec![v]));
            }
            let _ = v_tx.send(VoiceMsg::State(d));
        }
        "VOICE_SERVER_UPDATE" => {
            let _ = v_tx.send(VoiceMsg::Server(d));
        }
        "STREAM_CREATE" | "STREAM_UPDATE" | "STREAM_SERVER_UPDATE" | "STREAM_DELETE" => {
            let _ = v_tx.send(VoiceMsg::Stream(crate::golive::Msg::Gateway(
                t.to_string(),
                d,
            )));
        }
        "CALL_CREATE" | "CALL_UPDATE" => {
            let Some(cid) = d["channel_id"].as_str() else {
                return;
            };
            let ringing = d["ringing"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(String::from))
                .collect();
            tx.send(Event::Call {
                channel_id: cid.into(),
                ringing,
            });
            let vs: Vec<_> = d["voice_states"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| VoiceState::parse(v, None))
                .collect();
            if !vs.is_empty() {
                tx.send(Event::VoiceStates(vs));
            }
        }
        "CALL_DELETE" => {
            if let Some(cid) = d["channel_id"].as_str() {
                tx.send(Event::CallEnded(cid.into()));
            }
        }
        "MESSAGE_CREATE" => {
            if let Ok(m) = serde_json::from_value::<Message>(d) {
                tx.send(Event::MessageCreate(m));
            }
        }
        "MESSAGE_UPDATE" => {
            if let (Some(cid), Some(id)) = (
                d["channel_id"].as_str().map(String::from),
                d["id"].as_str().map(String::from),
            ) {
                let content = d["content"].as_str().map(String::from);
                let embeds = d
                    .get_mut("embeds")
                    .and_then(|e| serde_json::from_value(e.take()).ok());
                // ピン留め・解除でも MESSAGE_UPDATE が届く（本文は付かない）
                let pinned = d["pinned"].as_bool();
                let edit = crate::model::MessageEdit::from_update(&d);
                tx.send(Event::MessageUpdate {
                    channel_id: cid,
                    id,
                    content,
                    embeds,
                    pinned,
                    edit,
                });
            }
        }
        "MESSAGE_DELETE" => {
            if let (Some(cid), Some(id)) = (d["channel_id"].as_str(), d["id"].as_str()) {
                tx.send(Event::MessageDelete {
                    channel_id: cid.into(),
                    id: id.into(),
                });
            }
        }
        // ここに種類を足したら handles() にも足す（足さないと dispatch_raw が解析せずに捨てる）
        t if rest::FORWARDED_EVENTS.contains(&t) => {
            // 画面ではまだ使っていないものも多いので、急がず届ける
            tx.send_lazy(Event::Gateway {
                t: t.to_string(),
                d,
            });
        }
        _ => {}
    }
}

// ---- ボイス ----

fn voice_state_payload(guild_id: Option<&str>, channel_id: Option<&str>, ctl: &VoiceCtl) -> Value {
    use std::sync::atomic::Ordering::Relaxed;
    json!({ "op": 4, "d": {
        "guild_id": guild_id,
        "channel_id": channel_id,
        "self_mute": ctl.mute.load(Relaxed) || ctl.deaf.load(Relaxed),
        "self_deaf": ctl.deaf.load(Relaxed),
        "self_video": false,
    }})
}

/// 接続先と、そろうのを待っている情報
struct Target {
    guild_id: Option<String>,
    channel_id: String,
    ring: bool,
    connected: bool,
}

async fn voice_task(
    me_id: String,
    api: Api,
    tx: Tx,
    gw_tx: UnboundedSender<Value>,
    v_tx: UnboundedSender<VoiceMsg>,
    mut rx: UnboundedReceiver<VoiceMsg>,
    ctl: Arc<VoiceCtl>,
) {
    let mut session: Option<crate::voice::Session> = None;
    let fluxer = api.cdn.fluxer;
    // Fluxer の VC の接続 ID。抜ける・移る・ミュートを変えるときの op 4 に付ける
    // （付けないと別の接続を開いてしまう）
    let mut connection: Option<String> = None;
    let mut stream = {
        let (tx, ctl2, v_tx) = (tx.clone(), ctl.clone(), v_tx.clone());
        let waker = crate::wake::Waker::new(move |d| match d {
            None => ctl2.waker().wake(),
            Some(d) => ctl2.waker().wake_after(d),
        });
        crate::golive::Manager::new(
            me_id.clone(),
            gw_tx.clone(),
            move |e| tx.send(Event::Stream(e)),
            move |m| {
                let _ = v_tx.send(VoiceMsg::Stream(m));
            },
            ctl.screen.clone(),
            waker,
        )
    };
    let mut session_id: Option<String> = None;
    // READY で教わった、このクライアントのゲートウェイの session_id。自分の VOICE_STATE_UPDATE でも
    // これと違うものはほかの端末のもの
    let mut gateway_session: Option<String> = None;
    let mut target: Option<Target> = None;
    let mut ringing: Option<tokio::task::JoinHandle<()>> = None;
    // ボイスサーバーへの接続の試行番号。入り直し・抜けたら進め、古い試行の結果を捨てる
    let mut connect_gen: u64 = 0;
    // つなぎかけの試行。新しい試行を始めたら止める（songbird のタイムアウトまで残さない）
    let mut connecting_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let msg = tokio::select! {
            m = rx.recv() => match m { Some(m) => m, None => return },
            // VC に入っていないときは起きない（毎秒 50 回の空回りをしない）
            _ = tick.tick(), if session.is_some() => {
                if let Some(s) = &mut session { s.tick(); }
                continue;
            }
        };
        match msg {
            VoiceMsg::Stream(m) => {
                let place = match (&target, &session_id) {
                    (Some(t), Some(sid)) if t.connected => Some(crate::golive::Place {
                        guild_id: t.guild_id.as_deref(),
                        channel_id: &t.channel_id,
                        session_id: sid,
                    }),
                    _ => None,
                };
                stream.handle(m, place);
            }
            VoiceMsg::Join {
                guild_id,
                channel_id,
                ring,
            } => {
                if let Some(task) = ringing.take() {
                    task.abort();
                }
                stream.stop_all();
                connect_gen += 1;
                if let Some(task) = connecting_task.take() {
                    task.abort();
                }
                if let Some(s) = &mut session {
                    s.leave();
                }
                let _ = gw_tx.send(with_connection(
                    fluxer,
                    connection.as_deref(),
                    voice_state_payload(guild_id.as_deref(), Some(&channel_id), &ctl),
                ));
                tx.send(Event::Voice(VoiceStatus::Connecting {
                    guild_id: guild_id.clone(),
                    channel_id: channel_id.clone(),
                }));
                target = Some(Target {
                    guild_id,
                    channel_id,
                    ring,
                    connected: false,
                });
            }
            VoiceMsg::Leave => {
                if let Some(task) = ringing.take() {
                    task.abort();
                }
                stream.stop_all();
                connect_gen += 1;
                if let Some(task) = connecting_task.take() {
                    task.abort();
                }
                if let Some(t) = target.take() {
                    let _ = gw_tx.send(with_connection(
                        fluxer,
                        connection.as_deref(),
                        voice_state_payload(t.guild_id.as_deref(), None, &ctl),
                    ));
                }
                connection = None;
                if let Some(s) = &mut session {
                    s.leave();
                }
                tx.send(Event::Voice(VoiceStatus::Disconnected));
            }
            VoiceMsg::Shutdown(done) => {
                if let Some(task) = ringing.take() {
                    task.abort();
                }
                stream.stop_all();
                if let Some(t) = target.take() {
                    let _ = gw_tx.send(with_connection(
                        fluxer,
                        connection.as_deref(),
                        voice_state_payload(t.guild_id.as_deref(), None, &ctl),
                    ));
                }
                if let Some(s) = &mut session {
                    s.leave();
                }
                let _ = done.send(());
                return;
            }
            VoiceMsg::Flags => {
                if let Some(t) = &target {
                    let _ = gw_tx.send(with_connection(
                        fluxer,
                        connection.as_deref(),
                        voice_state_payload(t.guild_id.as_deref(), Some(&t.channel_id), &ctl),
                    ));
                }
            }
            VoiceMsg::Ready(sid) => {
                gateway_session = sid;
                // 一からログインし直した: 前のセッションの VC の接続は無くなっている
                connection = None;
                let Some(t) = &target else { continue };
                if t.connected {
                    // 前のセッションごと VC の接続は切れている（Discord 側では古いセッションの状態が消える）。
                    // 入り直しの op 4 は送らない（その間にほかの端末で入っていたら奪ってしまう）
                    if let Some(task) = ringing.take() {
                        task.abort();
                    }
                    stream.stop_all();
                    connect_gen += 1;
                    if let Some(task) = connecting_task.take() {
                        task.abort();
                    }
                    target = None;
                    if let Some(s) = &mut session {
                        s.leave();
                    }
                    tx.send(Event::Voice(VoiceStatus::Disconnected));
                } else {
                    // 入ろうとしている途中: 自分で押した操作なので、新しいセッションで頼み直す
                    // （前のセッションで送った op 4 は無効になっている）
                    session_id = None;
                    let _ = gw_tx.send(with_connection(
                        fluxer,
                        connection.as_deref(),
                        voice_state_payload(t.guild_id.as_deref(), Some(&t.channel_id), &ctl),
                    ));
                }
            }
            VoiceMsg::State(d) => {
                if d["user_id"].as_str() != Some(me_id.as_str()) {
                    continue;
                }
                let sid = d["session_id"].as_str();
                if !voice_state_is_ours(sid, gateway_session.as_deref()) {
                    // ほかの端末の VC の状態。入ったのなら VC はそちらに移ったので、手元だけ抜ける
                    // （op 4 で抜けるとほかの端末を追い出してしまう）
                    if d["channel_id"].is_string() && target.is_some() {
                        if let Some(task) = ringing.take() {
                            task.abort();
                        }
                        stream.stop_all();
                        connect_gen += 1;
                        if let Some(task) = connecting_task.take() {
                            task.abort();
                        }
                        target = None;
                        if let Some(s) = &mut session {
                            s.leave();
                        }
                        tx.send(Event::Voice(VoiceStatus::Disconnected));
                    }
                    continue;
                }
                session_id = sid.map(String::from);
                if fluxer {
                    connection = match d["channel_id"].as_str() {
                        None => None,
                        Some(_) => d["connection_id"].as_str().map(String::from).or(connection),
                    };
                }
                match d["channel_id"].as_str() {
                    // 抜けた・切断された
                    None => {
                        if let Some(task) = ringing.take() {
                            task.abort();
                        }
                        stream.stop_all();
                        if target.take().is_some() {
                            connect_gen += 1;
                            if let Some(task) = connecting_task.take() {
                                task.abort();
                            }
                            if let Some(s) = &mut session {
                                s.leave();
                            }
                            tx.send(Event::Voice(VoiceStatus::Disconnected));
                        }
                    }
                    // 別のチャンネルに移動させられた
                    Some(cid) => {
                        if let Some(t) = &mut target {
                            if t.channel_id != cid {
                                // 配信は元のチャンネルのものなので止める
                                stream.stop_all();
                                t.channel_id = cid.to_string();
                                if t.connected {
                                    tx.send(Event::Voice(VoiceStatus::Connected {
                                        guild_id: t.guild_id.clone(),
                                        channel_id: t.channel_id.clone(),
                                    }));
                                }
                            }
                        }
                    }
                }
            }
            VoiceMsg::Server(d) => {
                let Some(t) = &mut target else { continue };
                if fluxer {
                    if let Some(c) = d["connection_id"].as_str() {
                        connection = Some(c.to_string());
                    }
                }
                let begun = if fluxer {
                    // Fluxer: LiveKit の endpoint と token（session_id は使わない）
                    let (Some(endpoint), Some(token)) =
                        (d["endpoint"].as_str(), d["token"].as_str())
                    else {
                        if d["p2p"].as_bool() == Some(true) {
                            tx.send(Event::Voice(VoiceStatus::Error(
                                tr!(
                                    "Fluxer の P2P 通話にはまだ対応していません",
                                    "Fluxer peer-to-peer calls aren't supported yet",
                                    "暂不支持 Fluxer 的点对点通话"
                                )
                                .into(),
                            )));
                        }
                        continue;
                    };
                    #[cfg(feature = "fluxer-voice")]
                    {
                        let s = session
                            .get_or_insert_with(|| crate::voice::Session::fluxer(ctl.clone()));
                        s.begin_connect_fluxer(endpoint, token, d["e2ee_key"].as_str())
                    }
                    #[cfg(not(feature = "fluxer-voice"))]
                    {
                        let _ = (endpoint, token);
                        Err(anyhow::anyhow!(
                            "{}",
                            tr!(
                                "このビルドでは Fluxer のボイスチャットを使えません",
                                "Fluxer voice chat isn't available in this build",
                                "此版本无法使用 Fluxer 语音聊天"
                            )
                        ))
                    }
                } else {
                    let (Some(endpoint), Some(token), Some(sid)) =
                        (d["endpoint"].as_str(), d["token"].as_str(), &session_id)
                    else {
                        continue;
                    };
                    let s =
                        session.get_or_insert_with(|| crate::voice::Session::discord(ctl.clone()));
                    s.begin_connect_discord(
                        t.guild_id.as_deref(),
                        &t.channel_id,
                        endpoint,
                        sid,
                        token,
                        &me_id,
                    )
                };
                connect_gen += 1;
                if let Some(task) = connecting_task.take() {
                    task.abort();
                }
                let gen = connect_gen;
                // つながるまで（songbird は最長で 10 秒 × 5 回）ここで待つと、抜ける・ミュートなどの操作と
                // 20ms ごとの送信の切り替えが止まるので、別のタスクで待って結果を Connected で受け取る
                let result = match begun {
                    Ok(connecting) => {
                        let v_tx = v_tx.clone();
                        if let Some(old) = connecting_task.take() {
                            old.abort();
                        }
                        connecting_task = Some(tokio::spawn(async move {
                            let result = connecting.await.map_err(|e| format!("{e:#}"));
                            let _ = v_tx.send(VoiceMsg::Connected { gen, result });
                        }));
                        continue;
                    }
                    Err(e) => Err(format!("{e:#}")),
                };
                let _ = v_tx.send(VoiceMsg::Connected { gen, result });
            }
            VoiceMsg::Connected { gen, result } => {
                if gen != connect_gen {
                    continue;
                }
                let (Some(t), Some(s)) = (&mut target, &mut session) else {
                    continue;
                };
                match result {
                    Ok(()) => {
                        s.finish_connect();
                        t.connected = true;
                        tx.send(Event::Voice(VoiceStatus::Connected {
                            guild_id: t.guild_id.clone(),
                            channel_id: t.channel_id.clone(),
                        }));
                        if std::mem::take(&mut t.ring) {
                            let path = format!("/channels/{}/call/ring", t.channel_id);
                            let api = api.clone();
                            let tx = tx.clone();
                            if let Some(task) = ringing.take() {
                                task.abort();
                            }
                            ringing = Some(tokio::spawn(async move {
                                if let Err(e) =
                                    api.post(&path, &json!({ "recipients": null })).await
                                {
                                    tx.send(Event::Error(tr!(
                                        "呼び出し失敗: {e:#}",
                                        "Request failed: {e:#}",
                                        "请求失败：{e:#}",
                                    )));
                                }
                            }));
                        }
                    }
                    Err(e) => {
                        stream.stop_all();
                        s.leave();
                        tx.send(Event::Voice(VoiceStatus::Error(e)));
                        let _ = gw_tx.send(with_connection(
                            fluxer,
                            connection.as_deref(),
                            voice_state_payload(t.guild_id.as_deref(), None, &ctl),
                        ));
                        connection = None;
                        target = None;
                    }
                }
            }
        }
    }
}

/// Fluxer の op 4 に、今の VC の接続 ID を付ける（Discord と、まだ接続が無いときはそのまま）
fn with_connection(fluxer: bool, connection: Option<&str>, mut payload: Value) -> Value {
    if let (true, Some(c)) = (fluxer, connection) {
        payload["d"]["connection_id"] = c.into();
    }
    payload
}

/// 自分の VOICE_STATE_UPDATE が、このクライアントのセッションのものか。
/// READY の session_id をまだ知らない・届いた状態に session_id が無いときは、従来どおり自分のものとして扱う
fn voice_state_is_ours(state_session: Option<&str>, gateway_session: Option<&str>) -> bool {
    match (state_session, gateway_session) {
        (Some(state), Some(gateway)) => state == gateway,
        _ => true,
    }
}

/// 参加しているサーバーの一覧。Fluxer は owner（自分がオーナーか）を返さないので owner_id から決める
async fn my_guilds(api: &Api, me: &str) -> Result<Vec<Guild>> {
    if !api.cdn.fluxer {
        return api.get::<Vec<Guild>>("/users/@me/guilds").await;
    }
    let list = api.get::<Vec<Value>>("/users/@me/guilds").await?;
    Ok(list
        .into_iter()
        .filter_map(|mut g| {
            if g.get("owner").is_none() {
                g["owner"] = (g["owner_id"].as_str() == Some(me)).into();
            }
            serde_json::from_value(g).ok()
        })
        .collect())
}

/// サーバー一覧と DM 一覧を取る（接続時と、一から identify し直したとき）
async fn load_lists(api: Api, tx: Tx, me: String) {
    match my_guilds(&api, &me).await {
        Ok(g) => {
            let mut perms = api.guild_perms.map.lock().unwrap();
            for guild in &g {
                perms.insert(guild.id.clone(), if guild.owner { u64::MAX } else { 0 });
            }
            drop(perms);
            api.guild_perms.mark_loaded();
            tx.send(Event::Guilds(g))
        }
        Err(e) => {
            api.guild_perms.mark_loaded();
            tx.send(Event::Error(tr!(
                "サーバー一覧: {e:#}",
                "Server list: {e:#}",
                "服务器列表：{e:#}",
            )))
        }
    }
    match api.get::<Vec<Channel>>("/users/@me/channels").await {
        Ok(c) => tx.send(Event::Dms(c)),
        Err(e) => tx.send(Event::Error(tr!(
            "DM一覧: {e:#}",
            "DM list: {e:#}",
            "私信列表：{e:#}",
        ))),
    }
}

/// API に送ってよいパスか。"/" で始まり、"..", ".", 空の区切り、"#", "\\" を含まない
fn path_is_safe(path: &str) -> bool {
    let p = path.split('?').next().unwrap_or(path);
    p.starts_with('/')
        && !p.contains(['#', '\\'])
        && !path.contains('#')
        && p[1..]
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// 429 の待ちを覚えるキー。Discord のバケットは主要な ID（チャンネル・サーバー・Webhook）ごとなので、
/// それ以外の ID（メッセージ・ユーザーなど）と絵文字は一つにまとめる。
/// そうしないとメッセージごとに別のキーになり、429 の待ちが次のリクエストに効かない
fn route_key(method: &reqwest::Method, path: &str) -> String {
    let p = path.split('?').next().unwrap_or(path);
    let segs: Vec<&str> = p.split('/').collect();
    let mut out = Vec::with_capacity(segs.len());
    for (i, seg) in segs.iter().enumerate() {
        let prev = if i > 0 { segs[i - 1] } else { "" };
        let major = matches!(prev, "channels" | "guilds" | "webhooks");
        let id_like = crate::model::is_snowflake(seg);
        if prev == "reactions" {
            out.push(":emoji");
        } else if id_like && !major {
            out.push(":id");
        } else {
            out.push(seg);
        }
    }
    format!("{} {}", method, out.join("/"))
}

#[cfg(test)]
mod path_tests {
    use super::*;
    use reqwest::Method;

    #[test]
    fn rejects_paths_that_escape() {
        assert!(path_is_safe("/channels/1/messages"));
        assert!(path_is_safe("/guilds/1/messages/search?content=a%2Fb"));
        assert!(!path_is_safe("/channels/../../users/@me/x#/messages"));
        assert!(!path_is_safe("/channels/1/./messages"));
        assert!(!path_is_safe("/channels//messages"));
        assert!(!path_is_safe("channels/1"));
        assert!(!path_is_safe("/channels/1\\x"));
    }

    #[test]
    fn route_key_groups_minor_ids() {
        let a = route_key(&Method::POST, "/channels/1/messages/2/ack");
        let b = route_key(&Method::POST, "/channels/1/messages/3/ack");
        assert_eq!(a, b);
        assert_ne!(a, route_key(&Method::POST, "/channels/9/messages/2/ack"));
        assert_eq!(
            route_key(
                &Method::PUT,
                "/channels/1/messages/2/reactions/%F0%9F%91%8D/@me"
            ),
            route_key(&Method::PUT, "/channels/1/messages/5/reactions/x%3A7/@me"),
        );
        assert_eq!(
            route_key(&Method::GET, "/guilds/4/members?limit=1"),
            "GET /guilds/4/members"
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn guild_loads_coalesce_and_retry_changes_during_flight() {
        let mut loads = super::GuildLoads::default();
        assert!(loads.request("a"));
        assert!(!loads.request("a"));
        assert!(loads.request("b"));
        let revision = loads.revision("a");
        assert!(!loads.request("a"));
        assert!(!loads.finish("a", revision));
        assert!(loads.finish("a", loads.revision("a")));
        assert!(loads.request("a"));
        assert!(loads.finish("b", loads.revision("b")));
    }

    use super::*;

    #[tokio::test]
    async fn delete_notifies_only_after_http_success() {
        use std::io::{Read, Write};
        for (status, success) in [
            ("204 No Content", true),
            ("500 Internal Server Error", false),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = [0; 2048];
                let n = socket.read(&mut request).unwrap();
                assert!(String::from_utf8_lossy(&request[..n])
                    .starts_with("DELETE /channels/c/messages/m HTTP/1.1\r\n"));
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            });
            let api = Api {
                base: format!("http://{addr}").into(),
                cdn: Default::default(),
                http: reqwest::Client::builder().no_proxy().build().unwrap(),
                token: "test".into(),
                roles: Default::default(),
                guild_perms: Default::default(),
                limits: Default::default(),
            };
            let (sender, events) = std::sync::mpsc::channel();
            let tx = Tx {
                tx: sender,
                ctx: crate::wake::Waker::default(),
            };
            let result = delete_message(&api, &tx, "c".into(), "m".into()).await;
            server.join().unwrap();
            assert_eq!(result.is_ok(), success);
            if success {
                assert!(
                    matches!(events.try_recv(), Ok(Event::MessageDelete { channel_id, id }) if channel_id == "c" && id == "m")
                );
            } else {
                assert!(events.try_recv().is_err());
            }
        }
    }

    #[tokio::test]
    async fn ack_http_error_notifies_backend_and_success_does_not() {
        use std::io::{Read, Write};
        for (status, fails) in [
            ("500 Internal Server Error", true),
            ("204 No Content", false),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = [0; 2048];
                let n = socket.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..n]);
                assert!(
                    request.starts_with("POST /channels/c/messages/m/ack HTTP/1.1\r\n"),
                    "{request}"
                );
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            });
            let api = Api {
                base: format!("http://{addr}").into(),
                cdn: Default::default(),
                http: reqwest::Client::builder().no_proxy().build().unwrap(),
                token: "test".into(),
                roles: Default::default(),
                guild_perms: Default::default(),
                limits: Default::default(),
            };
            let (sender, events) = std::sync::mpsc::channel();
            let tx = Tx {
                tx: sender,
                ctx: crate::wake::Waker::default(),
            };
            let result = send_ack(&api, &tx, "c".into(), "m".into()).await;
            server.join().unwrap();
            assert_eq!(result.is_err(), fails);
            if fails {
                assert!(
                    matches!(events.try_recv(), Ok(Event::AckFailed { channel_id, message_id }) if channel_id == "c" && message_id == "m")
                );
            } else {
                assert!(
                    matches!(events.try_recv(), Ok(Event::AckSucceeded { channel_id, message_id }) if channel_id == "c" && message_id == "m")
                );
            }
        }
    }

    #[tokio::test]
    async fn api_read_timeout_releases_a_stalled_request() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (release, done) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (_socket, _) = listener.accept().unwrap();
            let _ = done.recv_timeout(Duration::from_secs(5));
        });
        let client = api_client(Duration::from_secs(1), Duration::from_millis(100)).unwrap();
        let result = client.get(format!("http://{addr}/")).send().await;
        let _ = release.send(());
        server.join().unwrap();
        assert!(result.unwrap_err().is_timeout());
    }

    #[test]
    fn rate_limit_delay_validates_untrusted_values() {
        assert_eq!(retry_delay(&json!({})).unwrap(), Duration::from_secs(1));
        assert_eq!(
            retry_delay(&json!({ "retry_after": 1.5 })).unwrap(),
            Duration::from_millis(1500)
        );
        assert_eq!(
            retry_delay(&json!({ "retry_after": 0 })).unwrap(),
            Duration::from_millis(100)
        );
        for invalid in [json!(-1), json!(1e100), json!("bad"), json!([])] {
            assert!(retry_delay(&json!({ "retry_after": invalid })).is_err());
        }
    }

    #[test]
    fn exhausted_bucket_waits_for_reset() {
        let mut h = reqwest::header::HeaderMap::new();
        assert_eq!(bucket_exhausted(&h), None);
        h.insert("x-ratelimit-remaining", "1".parse().unwrap());
        h.insert("x-ratelimit-reset-after", "2.5".parse().unwrap());
        assert_eq!(bucket_exhausted(&h), None);
        h.insert("x-ratelimit-remaining", "0".parse().unwrap());
        assert_eq!(bucket_exhausted(&h), Some(Duration::from_millis(2500)));
        h.insert("x-ratelimit-reset-after", "999".parse().unwrap());
        assert_eq!(bucket_exhausted(&h), None);
    }

    #[test]
    fn retry_after_header_is_read_first() {
        let mut h = reqwest::header::HeaderMap::new();
        assert_eq!(retry_after_header(&h), None);
        h.insert(reqwest::header::RETRY_AFTER, "3".parse().unwrap());
        assert_eq!(retry_after_header(&h), Some(Duration::from_secs(3)));
        h.insert(reqwest::header::RETRY_AFTER, "-1".parse().unwrap());
        assert_eq!(retry_after_header(&h), None);
    }

    #[tokio::test]
    async fn html_429_fails_without_retrying() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 2048];
            let _ = socket.read(&mut request).unwrap();
            let body = "<html>banned</html>";
            write!(
                socket,
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            // 2 回目は来ないはず
            listener.set_nonblocking(true).unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            assert!(listener.accept().is_err(), "再試行してはいけない");
        });
        let api = Api {
            base: format!("http://{addr}").into(),
            cdn: Default::default(),
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            token: "test".into(),
            roles: Default::default(),
            guild_perms: Default::default(),
            limits: Default::default(),
        };
        let result = api.delete("/x").await;
        server.join().unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn http_error_display_hides_body() {
        let e = HttpError {
            status: 400,
            head: "POST /x: 400 Bad Request".into(),
            body: r#"{"code": 50035, "message": "Invalid Form Body", "captcha_rqtoken": "secret"}"#
                .into(),
        };
        let shown = format!("{e} {e:?}");
        assert!(shown.contains("50035") && shown.contains("Invalid Form Body"));
        assert!(!shown.contains("secret"));
        let html = HttpError {
            status: 502,
            head: "GET /x: 502 Bad Gateway".into(),
            body: "<html>secret</html>".into(),
        };
        assert_eq!(html.to_string(), "GET /x: 502 Bad Gateway");
    }

    /// 大きいサーバーの GUILD_MEMBERS_CHUNK（1000人＋オンライン状態）相当
    fn members_chunk() -> Value {
        let members: Vec<Value> = (0..1000)
            .map(|i| json!({ "user": { "id": format!("{}", 10_000 + i), "username": format!("user{i}"), "global_name": format!("ユーザー {i}"), "avatar": "0123456789abcdef0123456789abcdef" }, "nick": null, "roles": ["1", "2", "3"], "joined_at": "2024-01-01T00:00:00+00:00" }))
            .collect();
        let presences: Vec<Value> = (0..1000)
            .map(|i| json!({ "user": { "id": format!("{}", 10_000 + i) }, "status": "online", "activities": [{ "type": 0, "name": "game" }] }))
            .collect();
        json!({ "op": 0, "s": 5, "t": "GUILD_MEMBERS_CHUNK", "d": { "guild_id": "42", "members": members, "presences": presences } })
    }

    struct Sink {
        tx: Tx,
        rx: std::sync::mpsc::Receiver<Event>,
        v_tx: UnboundedSender<VoiceMsg>,
    }

    /// 自分のセッション一覧からは、Discord がまとめた "all" の見え方を使う
    #[test]
    fn sessions_replace_reports_merged_own_presence() {
        let s = sink();
        let d = json!([
            { "session_id": "abcd", "status": "idle", "activities": [] },
            { "session_id": "all", "status": "online", "activities": [{ "type": 0, "name": "Riscord" }] },
        ]);
        dispatch("SESSIONS_REPLACE", d, &s.tx, &s.v_tx);
        let events: Vec<Event> = s.rx.try_iter().collect();
        assert!(
            matches!(&events[..], [Event::OwnPresence(p)] if p.status == "online" && p.activity.as_deref() == Some("プレイ中: Riscord"))
        );
    }

    fn sink() -> Sink {
        let (tx, rx) = std::sync::mpsc::channel();
        let (v_tx, _) = unbounded_channel();
        Sink {
            tx: Tx {
                tx,
                ctx: crate::wake::Waker::default(),
            },
            rx,
            v_tx,
        }
    }

    /// Discord と同じく、1接続で1つの圧縮文脈から Sync フラッシュで区切って送る
    fn zlib_stream(msgs: &[String]) -> Vec<Vec<u8>> {
        let mut z = flate2::Compress::new(flate2::Compression::default(), true);
        msgs.iter()
            .map(|m| {
                let mut out = Vec::with_capacity(m.len() + 1024);
                let mut input = m.as_bytes();
                loop {
                    if out.len() == out.capacity() {
                        out.reserve(64 * 1024);
                    }
                    let before = z.total_in();
                    z.compress_vec(input, &mut out, flate2::FlushCompress::Sync)
                        .unwrap();
                    input = &input[(z.total_in() - before) as usize..];
                    if input.is_empty() && out.len() < out.capacity() {
                        break;
                    }
                }
                out
            })
            .collect()
    }

    #[test]
    fn zlib_stream_roundtrip_with_fragments() {
        let big = members_chunk().to_string();
        let msgs = vec![
            json!({"op": 10, "d": {"heartbeat_interval": 41250}}).to_string(),
            big.clone(),
            json!({"op": 11}).to_string(),
            big,
            json!({"op": 0, "t": "MESSAGE_CREATE", "d": {"content": "日本語 ✓"}}).to_string(),
        ];
        let frames = zlib_stream(&msgs);
        assert!(frames.iter().all(|f| f.ends_with(&Inflater::SUFFIX)));
        let mut inf = Inflater::new();
        for (i, (f, m)) in frames.iter().zip(&msgs).enumerate() {
            // 分割受信: 途中までは None、最後の断片で1件そろう
            let parts: Vec<&[u8]> = if i % 2 == 1 {
                f.chunks(f.len() / 3 + 1).collect()
            } else {
                vec![&f[..]]
            };
            for (k, part) in parts.iter().enumerate() {
                let r = inf.push(part).unwrap().map(String::from);
                if k + 1 < parts.len() {
                    assert!(r.is_none());
                } else {
                    assert_eq!(r.as_deref(), Some(m.as_str()));
                }
            }
        }
        // 大きいメッセージの後は作業領域を取り直している
        assert!(inf.buf.capacity() <= Inflater::KEEP && inf.out.capacity() <= Inflater::KEEP * 4);
        // 壊れたデータはエラー（呼び出し側で再接続する）
        let mut inf = Inflater::new();
        assert!(inf.push(&[1, 2, 3, 4, 0, 0, 0xff, 0xff]).is_err());
    }

    #[test]
    fn decode_frame_text_and_binary() {
        let mut inf = Inflater::new();
        let v = decode_frame(&WsMsg::Text(r#"{"op":11}"#.into()), &mut inf)
            .unwrap()
            .unwrap();
        assert_eq!(v["op"], 11);
        let f = zlib_stream(&[r#"{"op":10,"d":{"heartbeat_interval":5}}"#.to_string()]).remove(0);
        let v = decode_frame(&WsMsg::Binary(f.into()), &mut inf)
            .unwrap()
            .unwrap();
        assert_eq!(v["d"]["heartbeat_interval"], 5);
        assert!(decode_frame(&WsMsg::Ping(Vec::new().into()), &mut inf)
            .unwrap()
            .is_none());
    }

    #[test]
    fn decode_frame_releases_large_output_and_keeps_stream_context() {
        let text = json!({"op": 0, "d": "x".repeat(2_000_000)}).to_string();
        let frames = zlib_stream(&[text, r#"{"op":11}"#.into()]);
        let mut inflater = Inflater::new();
        let first = decode_frame(&WsMsg::Binary(frames[0].clone().into()), &mut inflater)
            .unwrap()
            .unwrap();
        assert_eq!(first["d"].as_str().unwrap().len(), 2_000_000);
        assert_eq!(inflater.out.capacity(), 0);
        let next = decode_frame(&WsMsg::Binary(frames[1].clone().into()), &mut inflater)
            .unwrap()
            .unwrap();
        assert_eq!(next["op"], 11);
    }

    #[test]
    fn decode_frame_releases_large_invalid_json_and_continues() {
        let frames = zlib_stream(&["x".repeat(2_000_000), r#"{"op":11}"#.into()]);
        let mut inflater = Inflater::new();
        assert!(
            decode_frame(&WsMsg::Binary(frames[0].clone().into()), &mut inflater)
                .unwrap()
                .is_none()
        );
        assert_eq!(inflater.out.capacity(), 0);
        let next = decode_frame(&WsMsg::Binary(frames[1].clone().into()), &mut inflater)
            .unwrap()
            .unwrap();
        assert_eq!(next["op"], 11);
    }

    #[test]
    fn zlib_stream_decodes_independent_python_vectors() {
        // Python zlib.compressobj(), Z_SYNC_FLUSH; second packet reuses the first context.
        let first = [
            120, 156, 170, 86, 202, 47, 80, 178, 50, 52, 208, 81, 74, 81, 178, 170, 86, 202, 72,
            77, 44, 42, 73, 74, 77, 44, 137, 207, 204, 43, 73, 45, 42, 75, 204, 81, 178, 50, 49,
            53, 48, 48, 168, 173, 5, 0, 0, 0, 255, 255,
        ];
        let second = [170, 134, 168, 52, 172, 5, 0, 0, 0, 255, 255];
        for _ in 0..2 {
            let mut inf = Inflater::new();
            for (packet, expected) in [
                (&first[..], r#"{"op":10,"d":{"heartbeat_interval":45000}}"#),
                (&second[..], r#"{"op":11}"#),
            ] {
                for (i, byte) in packet.iter().enumerate() {
                    let got = inf.push(std::slice::from_ref(byte)).unwrap();
                    if i + 1 == packet.len() {
                        assert_eq!(got, Some(expected));
                    } else {
                        assert!(got.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn compressed_websocket_frames_work_after_reconnect() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for _ in 0..2 {
                let (client_io, server_io) = tokio::io::duplex(4096);
                let mut client = tokio_tungstenite::WebSocketStream::from_raw_socket(
                    client_io, tokio_tungstenite::tungstenite::protocol::Role::Client, None,
                ).await;
                let mut server = tokio_tungstenite::WebSocketStream::from_raw_socket(
                    server_io, tokio_tungstenite::tungstenite::protocol::Role::Server, None,
                ).await;
                let frames = zlib_stream(&[
                    r#"{"op":10,"d":{"heartbeat_interval":45000}}"#.into(),
                    r#"{"op":0,"t":"MESSAGE_UPDATE","d":{"channel_id":"1","id":"2","content":"test"}}"#.into(),
                ]);
                let split = frames[0].len() - 2;
                server.send(WsMsg::Binary(frames[0][..split].to_vec().into())).await.unwrap();
                server.send(WsMsg::Binary(frames[0][split..].to_vec().into())).await.unwrap();
                server.send(WsMsg::Binary(frames[1].clone().into())).await.unwrap();
                let mut inf = Inflater::new();
                assert!(decode_frame(&client.next().await.unwrap().unwrap(), &mut inf).unwrap().is_none());
                let hello = decode_frame(&client.next().await.unwrap().unwrap(), &mut inf).unwrap().unwrap();
                assert_eq!(hello["d"]["heartbeat_interval"], 45000);
                let event = decode_frame(&client.next().await.unwrap().unwrap(), &mut inf).unwrap().unwrap();
                let (kind, data) = split_payload(event);
                let s = sink();
                dispatch(&kind, data, &s.tx, &s.v_tx);
                assert!(matches!(s.rx.try_recv().unwrap(), Event::MessageUpdate { content: Some(c), .. } if c == "test"));
            }
        });
    }

    #[test]
    fn zlib_stream_enforces_compressed_and_expanded_limits() {
        let text = "a".repeat(128);
        let packet = zlib_stream(std::slice::from_ref(&text)).remove(0);
        let mut exact = Inflater::new();
        assert_eq!(
            exact.push_with_limit(&packet, 128).unwrap(),
            Some(text.as_str())
        );
        let mut expanded = Inflater::new();
        assert!(expanded.push_with_limit(&packet, 127).is_err());
        let mut compressed = Inflater::new();
        assert!(compressed.push_with_limit(&[1; 8], 10).unwrap().is_none());
        assert!(compressed.push_with_limit(&[2; 3], 10).is_err());
    }

    #[test]
    fn zlib_stream_continues_after_output_buffer_boundaries() {
        let messages: Vec<String> = [65_535, 65_536, 65_537, 131_072, 1]
            .into_iter()
            .map(|len| "x".repeat(len))
            .collect();
        let packets = zlib_stream(&messages);
        let mut inflater = Inflater::new();
        for (packet, expected) in packets.iter().zip(&messages) {
            assert_eq!(inflater.push(packet).unwrap(), Some(expected.as_str()));
        }
    }

    #[test]
    fn zlib_stream_releases_large_input_buffer_after_decoding() {
        let mut seed = 0x12345678u32;
        let text: String = (0..2_500_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                char::from(b'!' + (seed % 90) as u8)
            })
            .collect();
        let packet = zlib_stream(std::slice::from_ref(&text)).remove(0);
        assert!(packet.len() > Inflater::KEEP);
        let mut inflater = Inflater::new();
        assert_eq!(inflater.push(&packet).unwrap(), Some(text.as_str()));
        assert_eq!(inflater.buf.capacity(), 0);
    }

    #[test]
    fn zlib_stream_size_limit_is_exact() {
        // 上限ちょうどは通り、1 バイトでも超えたら止める（普段のテストで回せるよう上限を小さくして確かめる）
        let limit = 256 << 10;
        let packets = zlib_stream(&["x".repeat(limit), "next".into()]);
        let mut inflater = Inflater::new();
        assert_eq!(
            inflater
                .push_with_limit(&packets[0], limit)
                .unwrap()
                .unwrap()
                .len(),
            limit
        );
        assert_eq!(
            inflater.push_with_limit(&packets[1], limit).unwrap(),
            Some("next")
        );
        let packet = zlib_stream(&["x".repeat(limit + 1)]).remove(0);
        let mut inflater = Inflater::new();
        assert!(inflater.push_with_limit(&packet, limit).is_err());
    }

    /// 本物の上限（MAX_MESSAGE）で確かめる。メモリを多く使うので普段は回さない
    #[test]
    #[ignore]
    fn zlib_stream_actual_size_limit() {
        let limit = Inflater::MAX_MESSAGE;
        let exact = "x".repeat(limit);
        let packets = zlib_stream(&[exact, "next".into()]);
        let mut inflater = Inflater::new();
        assert_eq!(inflater.push(&packets[0]).unwrap().unwrap().len(), limit);
        assert_eq!(inflater.push(&packets[1]).unwrap(), Some("next"));
        drop(inflater);
        drop(packets);
        let over = "x".repeat(limit + 1);
        let packet = zlib_stream(std::slice::from_ref(&over)).remove(0);
        let mut inflater = Inflater::new();
        assert!(inflater.push(&packet).is_err());
    }

    #[test]
    #[ignore]
    fn bench_zlib_limit_allocation() {
        let limit = 2 << 20;
        let packet = zlib_stream(&["a".repeat(limit + 1)]).remove(0);
        let mut inf = Inflater::new();
        assert!(inf.push_with_limit(&packet, limit).is_err());
        println!("limit={limit}, output_capacity={}", inf.out.capacity());
    }

    /// 本物のゲートウェイに（トークン無しで）つなぎ、圧縮された Hello を展開できるか確かめる。identify は送らない
    /// cargo test --release live_gateway_hello -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_gateway_hello() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (ws, _) = tokio_tungstenite::connect_async(GATEWAY).await.unwrap();
            let (mut write, mut read) = ws.split();
            let mut inf = Inflater::new();
            let mut binary = false;
            let hello = loop {
                let m = read.next().await.unwrap().unwrap();
                binary |= matches!(m, WsMsg::Binary(_));
                if let Some(v) = decode_frame(&m, &mut inf).unwrap() {
                    break v;
                }
            };
            let _ = write.send(WsMsg::Close(None)).await;
            println!("LIVE binary={binary} hello={hello}");
            assert!(
                binary && hello["op"] == 10 && hello["d"]["heartbeat_interval"].as_u64().is_some()
            );
        });
    }

    /// 圧縮率と展開にかかる時間
    #[test]
    #[ignore]
    fn bench_zlib_stream() {
        let text = members_chunk().to_string();
        let frames = zlib_stream(&vec![text.clone(); 20]);
        let comp: usize = frames.iter().map(Vec::len).sum();
        let mut inf = Inflater::new();
        let t = std::time::Instant::now();
        for f in &frames {
            assert_eq!(inf.push(f).unwrap().unwrap().len(), text.len());
        }
        println!(
            "ZLIB {} KB -> {} KB/件 ({:.1}%), 展開 {:.3} ms/件",
            text.len() / 1024,
            comp / 20 / 1024,
            comp as f64 / 20.0 / text.len() as f64 * 100.0,
            t.elapsed().as_secs_f64() * 1000.0 / 20.0
        );
    }

    #[test]
    #[ignore]
    fn bench_large_decode_buffer_release() {
        let large = json!({"op": 0, "d": "x".repeat(2_000_000)}).to_string();
        let messages: Vec<String> = (0..20)
            .flat_map(|_| [large.clone(), r#"{"op":11}"#.into()])
            .collect();
        let frames: Vec<WsMsg> = zlib_stream(&messages)
            .into_iter()
            .map(|f| WsMsg::Binary(f.into()))
            .collect();
        for early_release in [false, true, true, false] {
            let mut inf = Inflater::new();
            let start = std::time::Instant::now();
            let mut retained = 0;
            for (i, frame) in frames.iter().enumerate() {
                let value: Value = if early_release {
                    decode_frame(frame, &mut inf).unwrap().unwrap()
                } else if let WsMsg::Binary(bytes) = frame {
                    serde_json::from_str(inf.push(bytes).unwrap().unwrap()).unwrap()
                } else {
                    unreachable!()
                };
                std::hint::black_box(value);
                if i % 2 == 0 {
                    retained = inf.out.capacity();
                }
            }
            println!(
                "{}: {:.3} ms/pair, retained after large={} bytes",
                if early_release { "early" } else { "previous" },
                start.elapsed().as_secs_f64() * 50.0,
                retained
            );
        }
    }

    #[test]
    #[ignore]
    fn bench_gzip_json() {
        use std::io::{Read, Write};
        let input = members_chunk().to_string();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(input.as_bytes()).unwrap();
        let gzip = encoder.finish().unwrap();
        let plain_start = std::time::Instant::now();
        for _ in 0..200 {
            std::hint::black_box(serde_json::from_slice::<Value>(input.as_bytes()).unwrap());
        }
        let plain_ms = plain_start.elapsed().as_secs_f64() * 5.0;
        let start = std::time::Instant::now();
        for _ in 0..200 {
            let mut output = Vec::new();
            flate2::read::GzDecoder::new(gzip.as_slice())
                .read_to_end(&mut output)
                .unwrap();
            assert_eq!(output, input.as_bytes());
            std::hint::black_box(serde_json::from_slice::<Value>(&output).unwrap());
        }
        println!(
            "gzip JSON: {} -> {} bytes, plain parse {:.3} ms, decode+parse {:.3} ms",
            input.len(),
            gzip.len(),
            plain_ms,
            start.elapsed().as_secs_f64() * 5.0
        );
    }

    /// 保存済みトークンで実際の REST を測る。gzip なし／ありのクライアントを交互に呼んで同じ条件で比べる
    /// cargo test --release live_rest_bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_rest_bench() {
        let token =
            std::fs::read_to_string(dirs::config_dir().unwrap().join("riscord").join("token"))
                .unwrap()
                .trim()
                .to_string();
        let ua = "Mozilla/5.0 (X11; Linux x86_64) riscord/0.1";
        let plain = Api {
            base: API.into(),
            cdn: Default::default(),
            http: reqwest::Client::builder()
                .user_agent(ua)
                .no_gzip()
                .build()
                .unwrap(),
            token: token.clone(),
            roles: Default::default(),
            guild_perms: Default::default(),
            limits: Default::default(),
        };
        let gzip = Api {
            base: API.into(),
            cdn: Default::default(),
            http: reqwest::Client::builder().user_agent(ua).build().unwrap(),
            token,
            roles: Default::default(),
            guild_perms: Default::default(),
            limits: Default::default(),
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let guilds: Vec<Guild> = gzip.get("/users/@me/guilds").await.unwrap();
            let dms: Vec<Channel> = gzip.get("/users/@me/channels").await.unwrap();
            let g = &guilds[0].id;
            let dm = dms.iter().max_by_key(|c| c.last_id()).unwrap().id.clone();
            let paths = [
                ("guilds", "/users/@me/guilds".to_string()),
                ("dms", "/users/@me/channels".to_string()),
                ("messages(50)", format!("/channels/{dm}/messages?limit=50")),
                ("guild channels", format!("/guilds/{g}/channels")),
            ];
            let stat = |v: &mut Vec<f64>| {
                v.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let n = v.len();
                format!(
                    "平均 {:6.1} p50 {:6.1} p95 {:6.1} p99 {:6.1}",
                    v.iter().sum::<f64>() / n as f64,
                    v[n / 2],
                    v[(n * 95 / 100).min(n - 1)],
                    v[(n * 99 / 100).min(n - 1)]
                )
            };
            let (mut all_p, mut all_g) = (Vec::new(), Vec::new());
            for (name, path) in &paths {
                let (mut vp, mut vg) = (Vec::new(), Vec::new());
                for i in 0..20 {
                    let order: [(&Api, bool); 2] = if i % 2 == 0 {
                        [(&plain, false), (&gzip, true)]
                    } else {
                        [(&gzip, true), (&plain, false)]
                    };
                    for (api, gz) in order {
                        let t = std::time::Instant::now();
                        let r = api.request(reqwest::Method::GET, path, None).await.unwrap();
                        let _ = r.bytes().await.unwrap();
                        let ms = t.elapsed().as_secs_f64() * 1000.0;
                        if gz {
                            vg.push(ms)
                        } else {
                            vp.push(ms)
                        }
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                }
                all_p.extend(vp.iter().copied());
                all_g.extend(vg.iter().copied());
                println!(
                    "REST {name:<15} gzipなし {}\n     {:<15} gzipあり {}",
                    stat(&mut vp),
                    "",
                    stat(&mut vg)
                );
            }
            println!("REST 全体 gzipなし n={} {}", all_p.len(), stat(&mut all_p));
            println!("REST 全体 gzipあり n={} {}", all_g.len(), stat(&mut all_g));
        });
    }

    /// 保存済みトークンで identify し、READY までの時間と受信バイト数を測る（オフライン表示で接続）
    async fn ready_once(url: &str, token: &str) -> (f64, usize, usize, f64) {
        let t0 = std::time::Instant::now();
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let (mut write, mut read) = ws.split();
        let mut inf = Inflater::new();
        let (mut wire, mut json_bytes, mut parse_ms) = (0usize, 0usize, 0.0);
        let mut identified = false;
        loop {
            let m = read.next().await.unwrap().unwrap();
            wire += m.len();
            let tp = std::time::Instant::now();
            let Some(v) = decode_frame(&m, &mut inf).unwrap() else {
                continue;
            };
            parse_ms += tp.elapsed().as_secs_f64() * 1000.0;
            json_bytes += match &m {
                WsMsg::Text(t) => t.len(),
                _ => inf.out.len(),
            };
            if !identified {
                let identify = json!({ "op": 2, "d": { "token": token, "properties": identify_properties(),
                    "presence": { "status": "invisible", "since": 0, "activities": [], "afk": false }, "compress": false } });
                write
                    .send(WsMsg::Text(identify.to_string().into()))
                    .await
                    .unwrap();
                identified = true;
            }
            if v["t"] == "READY" {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let _ = write.send(WsMsg::Close(None)).await;
                return (ms, wire, json_bytes, parse_ms);
            }
        }
    }

    /// cargo test --release live_gateway_ready -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_gateway_ready() {
        let token =
            std::fs::read_to_string(dirs::config_dir().unwrap().join("riscord").join("token"))
                .unwrap()
                .trim()
                .to_string();
        let plain_url = "wss://gateway.discord.gg/?v=10&encoding=json";
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for i in 0..2 {
                for (name, url) in if i == 0 { [("圧縮なし", plain_url), ("zlib-stream", GATEWAY)] } else { [("zlib-stream", GATEWAY), ("圧縮なし", plain_url)] } {
                    let (ms, wire, json_bytes, parse) = ready_once(url, &token).await;
                    println!("READY {name:<11} 接続〜READY {ms:7.1} ms  受信 {:6} KB (JSON {:6} KB)  展開+解析 {parse:.1} ms", wire / 1024, json_bytes / 1024);
                    tokio::time::sleep(Duration::from_secs(6)).await;
                }
            }
        });
    }

    #[test]
    fn role_cache_expires() {
        let api = Api {
            base: API.into(),
            cdn: Default::default(),
            http: reqwest::Client::new(),
            token: String::new(),
            roles: Default::default(),
            guild_perms: Default::default(),
            limits: Default::default(),
        };
        let role = Role {
            id: "1".into(),
            name: "mod".into(),
            color: 0xff0000,
            position: 3,
            hoist: false,
            managed: Some(false),
            permissions: String::new(),
        };
        assert!(api.cached_roles("g").is_none());
        api.store_roles("g", std::slice::from_ref(&role));
        assert_eq!(api.cached_roles("g").unwrap()[0].name, "mod");
        // 期限切れは使わない
        api.roles.lock().unwrap().get_mut("g").unwrap().0 -=
            ROLE_CACHE_TTL + Duration::from_secs(1);
        assert!(api.cached_roles("g").is_none());
    }

    #[test]
    fn role_cache_keeps_guilds_separate_and_replaces_entries() {
        let api = Api {
            base: API.into(),
            cdn: Default::default(),
            http: reqwest::Client::new(),
            token: String::new(),
            roles: Default::default(),
            guild_perms: Default::default(),
            limits: Default::default(),
        };
        let role = |name: &str| Role {
            id: "1".into(),
            name: name.into(),
            color: 0,
            position: 0,
            hoist: false,
            managed: Some(false),
            permissions: String::new(),
        };
        api.store_roles("a", &[role("old")]);
        api.store_roles("b", &[role("other")]);
        api.store_roles("a", &[role("new")]);
        assert_eq!(api.cached_roles("a").unwrap()[0].name, "new");
        assert_eq!(api.cached_roles("b").unwrap()[0].name, "other");
        assert!(api.cached_roles("missing").is_none());
    }

    #[test]
    fn members_chunk_dispatch() {
        let s = sink();
        let v = members_chunk();
        let (t, d) = split_payload(v);
        dispatch(&t, d, &s.tx, &s.v_tx);
        let evs: Vec<Event> = s.rx.try_iter().collect();
        assert!(
            matches!(&evs[0], Event::GuildMembers(g, m) if g == "42" && m.len() == 1000 && m[999].user.as_ref().unwrap().id == "10999")
        );
        assert!(
            matches!(&evs[1], Event::Presences(p) if p.len() == 1000 && p[0].1.activity.as_deref() == Some("プレイ中: game"))
        );
    }

    #[test]
    fn message_update_dispatch() {
        let s = sink();
        let v = json!({ "op": 0, "t": "MESSAGE_UPDATE", "d": { "channel_id": "1", "id": "2", "content": "x", "embeds": [{ "type": "image", "url": "u" }] } });
        let (t, d) = split_payload(v);
        dispatch(&t, d, &s.tx, &s.v_tx);
        match s.rx.try_recv().unwrap() {
            Event::MessageUpdate {
                channel_id,
                id,
                content,
                embeds,
                ..
            } => {
                assert_eq!(
                    (channel_id.as_str(), id.as_str(), content.as_deref()),
                    ("1", "2", Some("x"))
                );
                assert_eq!(embeds.unwrap()[0].url.as_deref(), Some("u"));
            }
            _ => panic!(),
        }
        // 配列など想定外の形でも落ちない
        let (t, d) = split_payload(json!([1, 2]));
        assert!(t.is_empty() && d.is_null());
    }

    #[test]
    fn split_payload_matches_previous_behavior() {
        for value in [
            json!({"t": "READY", "d": {"guilds": [1, 2]}}),
            json!({"t": 123, "d": null}),
            json!({"t": "X"}),
            json!({"d": [1, 2]}),
            json!(null),
            json!([1, 2]),
        ] {
            let expected = (
                value["t"].as_str().unwrap_or("").to_string(),
                value["d"].clone(),
            );
            assert_eq!(split_payload(value), expected);
        }
    }

    /// cargo test --release bench_dispatch -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_dispatch() {
        let s = sink();
        let text = members_chunk().to_string();
        let n = 200;
        let mut samples = Vec::with_capacity(n);
        let t0 = std::time::Instant::now();
        for _ in 0..n {
            let start = std::time::Instant::now();
            let v: Value = serde_json::from_str(&text).unwrap();
            let (t, d) = split_payload(v);
            dispatch(&t, d, &s.tx, &s.v_tx);
            s.rx.try_iter().for_each(drop);
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let elapsed = t0.elapsed().as_secs_f64();
        samples.sort_by(f64::total_cmp);
        println!("GUILD_MEMBERS_CHUNK ({} KB) parse+dispatch: mean {:.3} ms, p95 {:.3} ms, p99 {:.3} ms, {:.1} events/s", text.len() / 1024, elapsed * 1000.0 / n as f64, samples[n * 95 / 100 - 1], samples[n * 99 / 100 - 1], n as f64 / elapsed);
    }

    /// 比べるために、dispatch が出すイベントと音声タスクへの転送を文字列にする
    #[test]
    fn member_list_subscribes_by_range_and_parses_updates() {
        let sub = member_subscription("10", "20", &[[0, 99], [100, 199]]);
        assert_eq!(sub["op"], 37, "全員を取る op 8 ではなく、範囲の購読");
        assert_eq!(
            sub["d"]["subscriptions"]["10"]["channels"]["20"],
            json!([[0, 99], [100, 199]])
        );
        let s = sink();
        let d = json!({
            "guild_id": "10", "id": "everyone", "member_count": 3, "online_count": 2,
            "groups": [{ "id": "online", "count": 2 }, { "id": "offline", "count": 1 }],
            "ops": [
                { "op": "SYNC", "range": [0, 99], "items": [
                    { "group": { "id": "online", "count": 2 } },
                    { "member": { "user": { "id": "1", "username": "a" }, "roles": [], "presence": { "user": { "id": "1" }, "status": "online", "activities": [] } } },
                    { "member": { "user": { "id": "2", "username": "b" }, "roles": [] } },
                    { "group": { "id": "offline", "count": 1 } },
                ] },
                { "op": "DELETE", "index": 2 },
                { "op": "INVALIDATE", "range": [100, 199] },
            ]
        });
        dispatch("GUILD_MEMBER_LIST_UPDATE", d, &s.tx, &s.v_tx);
        let events: Vec<Event> = s.rx.try_iter().collect();
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::GuildMembers(g, m) if g == "10" && m.len() == 2)));
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Presences(p) if p.len() == 1)));
        let Some(Event::MemberList {
            guild_id,
            list_id,
            groups,
            ops,
        }) = events
            .into_iter()
            .find(|e| matches!(e, Event::MemberList { .. }))
        else {
            panic!("一覧の差分")
        };
        assert_eq!((guild_id.as_str(), list_id.as_str()), ("10", "everyone"));
        assert_eq!(
            groups,
            vec![("online".to_string(), 2), ("offline".to_string(), 1)]
        );
        assert_eq!(
            ops[0],
            ListOp::Sync {
                range: [0, 99],
                items: vec![
                    ListItem::Group("online".into(), 2),
                    ListItem::Member("1".into()),
                    ListItem::Member("2".into()),
                    ListItem::Group("offline".into(), 1),
                ]
            }
        );
        assert_eq!(ops[1], ListOp::Delete { index: 2 });
        assert_eq!(ops[2], ListOp::Invalidate { range: [100, 199] });
    }

    #[test]
    fn reidentify_waits_longer_while_it_keeps_failing() {
        for _ in 0..50 {
            let first = reidentify_delay(0).as_millis() as u64;
            assert!((1000..5000).contains(&first), "最初は 1〜5 秒: {first}ms");
        }
        // 失敗が続けば延び、最長 5 分で止まる
        let d = reidentify_delay(6).as_millis() as u64;
        assert!((64_000..65_000).contains(&d), "{d}ms");
        let d = reidentify_delay(30).as_millis() as u64;
        assert!((300_000..301_000).contains(&d), "{d}ms");
    }

    #[test]
    fn reconnect_backs_off_and_stops_on_fatal_codes() {
        // 1, 2, 4 … 秒と延び、60 秒で止まる（揺らぎは 1 秒未満）
        for (n, secs) in [(0, 1), (1, 2), (2, 4), (5, 32), (6, 60), (20, 60)] {
            let d = reconnect_delay(n).as_millis() as u64;
            assert!(
                d >= secs * 1000 && d < secs * 1000 + 1000,
                "{n} 回目: {d}ms"
            );
        }
        assert!(
            matches!(close_action(4004), GatewayEnd::Fatal(_)),
            "トークン無効はやめる"
        );
        assert!(matches!(close_action(4014), GatewayEnd::Fatal(_)));
        assert_eq!(
            close_action(4009),
            GatewayEnd::Reidentify,
            "セッション期限切れは一から"
        );
        assert_eq!(close_action(4007), GatewayEnd::Reidentify);
        assert_eq!(close_action(4000), GatewayEnd::Resume, "その他は再開を試す");
        assert_eq!(close_action(1006), GatewayEnd::Resume);
    }

    #[test]
    fn gateway_rejects_zero_heartbeat_interval() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("ws://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
                ws.send(WsMsg::Text(
                    r#"{"op":10,"d":{"heartbeat_interval":0}}"#.into(),
                ))
                .await
                .unwrap();
            });
            let s = sink();
            let (_out_tx, mut out) = unbounded_channel();
            let status = Mutex::new(MyPresence {
                status: "online".into(),
                activity: true,
            });
            let mut session = GatewaySession::default();
            let mut ready = false;
            let mut hello = false;
            let result = gateway_once_at(
                &base,
                false,
                "tok",
                &s.tx,
                &mut out,
                &status,
                &s.v_tx,
                &mut session,
                &mut ready,
                &mut hello,
            )
            .await;
            assert!(result.is_err());
            assert!(!ready);
            server.await.unwrap();
        });
    }

    #[test]
    fn gateway_resumes_session_and_handles_invalid_session() {
        // 本物の代わりに手元で WebSocket サーバーを立て、READY → 切断 → RESUME の流れを確かめる
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("ws://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let mut firsts = Vec::new();
                for step in 0..2 {
                    let (sock, _) = listener.accept().await.unwrap();
                    let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
                    ws.send(WsMsg::Text(r#"{"op":10,"d":{"heartbeat_interval":45000}}"#.into())).await.unwrap();
                    let first: Value = match ws.next().await.unwrap().unwrap() { WsMsg::Text(t) => serde_json::from_str(&t).unwrap(), m => panic!("{m:?}") };
                    firsts.push(first);
                    if step == 0 {
                        let ready = json!({ "op": 0, "s": 5, "t": "READY", "d": { "session_id": "sess", "resume_gateway_url": "ws://unused", "guilds": [] } });
                        ws.send(WsMsg::Text(ready.to_string().into())).await.unwrap();
                        // Discord から再接続を頼む
                        ws.send(WsMsg::Text(r#"{"op":7,"d":null}"#.into())).await.unwrap();
                    } else {
                        ws.send(WsMsg::Text(r#"{"op":0,"s":6,"t":"RESUMED","d":{}}"#.into())).await.unwrap();
                        ws.send(WsMsg::Text(r#"{"op":9,"d":false}"#.into())).await.unwrap();
                    }
                    let _ = ws.next().await;
                }
                firsts
            });
            let s = sink();
            let (_out_tx, mut out) = unbounded_channel();
            let status = Mutex::new(MyPresence { status: "online".into(), activity: true });
            let mut session = GatewaySession::default();
            // 1回目: identify して READY を受け、op 7 で「再開」
            let mut ready = false;
            let mut hello = false;
            let end = gateway_once_at(&base, false, "tok", &s.tx, &mut out, &status, &s.v_tx, &mut session, &mut ready, &mut hello).await.unwrap();
            assert_eq!(end, GatewayEnd::Resume);
            assert!(ready);
            assert!(hello, "Hello を受けた");
            assert_eq!((session.id.as_deref(), session.seq), (Some("sess"), Some(5)));
            // 2回目: RESUME を送り、op 9 (false) で「一から」
            let mut ready = false;
            session.resume_url = Some(base.clone());
            let end = gateway_once_at(&base, false, "tok", &s.tx, &mut out, &status, &s.v_tx, &mut session, &mut ready, &mut hello).await.unwrap();
            assert_eq!(end, GatewayEnd::Reidentify);
            assert!(ready, "RESUMED でつながった扱い");
            let firsts = server.await.unwrap();
            assert_eq!(firsts[0]["op"], 2, "最初は identify");
            assert_eq!(firsts[0]["d"]["presence"]["activities"][0]["name"], "Riscord");
            assert_eq!(firsts[1]["op"], 6, "再接続は RESUME");
            assert_eq!(firsts[1]["d"]["session_id"], "sess");
            assert_eq!(firsts[1]["d"]["seq"], 5);
        });
    }

    #[test]
    fn fluxer_gateway_identifies_translates_commands_and_reads_ready() {
        // Fluxer のつもりの手元のサーバー: identify の形、op 37 → 14 の変換、READY の正規化を通しで確かめる
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("ws://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
                ws.send(WsMsg::Text(
                    r#"{"op":10,"d":{"heartbeat_interval":41250}}"#.into(),
                ))
                .await
                .unwrap();
                let mut got = Vec::new();
                let first: Value = match ws.next().await.unwrap().unwrap() {
                    WsMsg::Text(t) => serde_json::from_str(&t).unwrap(),
                    m => panic!("{m:?}"),
                };
                got.push(first);
                let ready = json!({ "op": 0, "s": 1, "t": "READY", "d": {
                    "session_id": "s", "version": 1, "user": { "id": "1" },
                    "users": [{ "id": "2", "username": "friend" }],
                    "relationships": [{ "id": "2", "type": 1 }],
                    "read_states": [{ "id": "c", "last_message_id": "9", "mention_count": 1 }],
                    "guilds": [], "private_channels": []
                }});
                ws.send(WsMsg::Text(ready.to_string().into()))
                    .await
                    .unwrap();
                // READY のあとに届くコマンド（購読・見え方・Go Live）
                while got.len() < 3 {
                    match ws.next().await {
                        Some(Ok(WsMsg::Text(t))) => {
                            let v: Value = serde_json::from_str(&t).unwrap();
                            if v["op"] != 1 {
                                got.push(v);
                            }
                        }
                        _ => break,
                    }
                }
                ws.send(WsMsg::Text(r#"{"op":9,"d":false}"#.into()))
                    .await
                    .unwrap();
                let _ = ws.next().await;
                got
            });
            let s = sink();
            let (out_tx, mut out) = unbounded_channel();
            out_tx
                .send(member_subscription("g", "c", &[[0, 99]]))
                .unwrap();
            out_tx
                .send(json!({ "op": 18, "d": { "type": "guild" } }))
                .unwrap();
            out_tx
                .send(presence_payload(&MyPresence {
                    status: "dnd".into(),
                    activity: true,
                }))
                .unwrap();
            let status = Mutex::new(MyPresence {
                status: "idle".into(),
                activity: true,
            });
            let mut session = GatewaySession::default();
            let (mut ready, mut hello) = (false, false);
            let end = gateway_once_at(
                &base,
                true,
                "flx_tok",
                &s.tx,
                &mut out,
                &status,
                &s.v_tx,
                &mut session,
                &mut ready,
                &mut hello,
            )
            .await
            .unwrap();
            assert_eq!(end, GatewayEnd::Reidentify);
            let got = server.await.unwrap();
            assert_eq!(got[0]["op"], 2);
            assert_eq!(got[0]["d"]["token"], "flx_tok");
            assert_eq!(
                got[0]["d"]["presence"],
                json!({ "status": "idle", "afk": false })
            );
            assert!(got[0]["d"].get("compress").is_none());
            // Go Live（op 18）は送らず、購読は op 14、見え方はアクティビティなし
            assert_eq!(got[1]["op"], 14);
            assert_eq!(
                got[1]["d"]["subscriptions"]["g"]["member_list_channels"]["c"],
                json!([[0, 99]])
            );
            assert_eq!(
                got[2],
                json!({ "op": 3, "d": { "status": "dnd", "afk": false } })
            );
            let events: Vec<Event> = s.rx.try_iter().collect();
            let extra = events
                .iter()
                .find_map(|e| match e {
                    Event::ReadyExtra(v) => Some(v.clone()),
                    _ => None,
                })
                .expect("ReadyExtra");
            assert_eq!(extra["relationships"][0]["user"]["username"], "friend");
            assert_eq!(extra["read_state"]["entries"][0]["id"], "c");
        });
    }

    #[test]
    fn fluxer_voice_state_carries_the_connection_id() {
        let ctl = VoiceCtl::default();
        let leave = voice_state_payload(Some("g"), None, &ctl);
        // Discord・まだ接続が無いときは付けない（付けずに送ると Fluxer では新しい接続になる）
        assert!(with_connection(false, Some("c1"), leave.clone())["d"]
            .get("connection_id")
            .is_none());
        assert!(with_connection(true, None, leave.clone())["d"]
            .get("connection_id")
            .is_none());
        let sent = with_connection(true, Some("c1"), leave);
        assert_eq!(sent["d"]["connection_id"], "c1");
        assert!(sent["d"]["channel_id"].is_null());
    }

    #[test]
    fn presence_shows_riscord_activity_only_when_enabled() {
        let on = presence_payload(&MyPresence {
            status: "idle".into(),
            activity: true,
        });
        assert_eq!(on["op"], 3);
        assert_eq!(on["d"]["status"], "idle");
        assert_eq!(on["d"]["activities"][0]["name"], "Riscord");
        assert_eq!(on["d"]["activities"][0]["type"], 0, "プレイ中");
        assert!(
            on["d"]["activities"][0]["timestamps"]["start"]
                .as_u64()
                .unwrap()
                > 0
        );
        let again = presence_payload(&MyPresence {
            status: "online".into(),
            activity: true,
        });
        assert_eq!(
            again["d"]["activities"][0]["timestamps"], on["d"]["activities"][0]["timestamps"],
            "開始時刻は変わらない"
        );
        let off = presence_payload(&MyPresence {
            status: "online".into(),
            activity: false,
        });
        assert_eq!(off["d"]["activities"], json!([]));
    }

    #[test]
    fn profile_errors_are_explained() {
        let err = |status: u16, body: &str| {
            anyhow::Error::new(HttpError {
                status,
                head: format!("PATCH /users/@me: {status}"),
                body: body.into(),
            })
        };
        assert!(
            profile_error_text(&err(400, r#"{"captcha_key": ["captcha-required"]}"#))
                .contains("CAPTCHA")
        );
        assert!(profile_error_text(&err(
            400,
            r#"{"code": 50035, "errors": {"avatar": {"_errors": [{"code": "AVATAR_RATE_LIMIT"}]}}}"#
        ))
        .contains("アバターの変更が多すぎます"));
        assert!(
            profile_error_text(&err(400, r#"{"code": 50035, "errors": {"bio": {}}}"#))
                .contains("受け付けてもらえません")
        );
        assert!(profile_error_text(&anyhow::anyhow!("timeout")).contains("通信状態"));
    }

    #[test]
    fn compose_rejections_are_explained() {
        let err = |status: u16, body: &str| {
            anyhow::Error::new(HttpError {
                status,
                head: format!("POST /channels/1/messages: {status}"),
                body: body.into(),
            })
        };
        assert_eq!(
            compose_reject_reason(&err(413, "")).as_deref(),
            Some("ファイルが大きすぎます")
        );
        assert_eq!(compose_reject_reason(&err(400, r#"{"code": 50035, "errors": {"content": {"_errors": [{"code": "BASE_TYPE_MAX_LENGTH"}]}}}"#)).as_deref(), Some("本文が長すぎます"));
        assert_eq!(
            compose_reject_reason(&err(403, r#"{"code": 50013}"#)).as_deref(),
            Some("このチャンネルで送信する権限がありません")
        );
        assert!(
            compose_reject_reason(&err(500, "")).is_none(),
            "サーバー側の失敗は届いたか分からない"
        );
        assert!(compose_reject_reason(&anyhow::anyhow!("timeout")).is_none());
    }

    fn describe(e: &Event) -> String {
        match e {
            Event::Status(s) => format!("Status({s})"),
            Event::VoiceStates(v) => format!("VoiceStates({v:?})"),
            Event::Presences(p) => format!("Presences({p:?})"),
            Event::GuildMembers(g, m) => format!("GuildMembers({g}, {m:?})"),
            Event::Call {
                channel_id,
                ringing,
            } => format!("Call({channel_id}, {ringing:?})"),
            Event::CallEnded(c) => format!("CallEnded({c})"),
            Event::MessageCreate(m) => format!("MessageCreate({m:?})"),
            Event::MessageUpdate {
                channel_id,
                id,
                content,
                embeds,
                ..
            } => format!("MessageUpdate({channel_id}, {id}, {content:?}, {embeds:?})"),
            Event::MessageDelete { channel_id, id } => format!("MessageDelete({channel_id}, {id})"),
            Event::AuthFailed => "AuthFailed".into(),
            _ => "other".into(),
        }
    }

    /// 1件のフレーム文字列を、従来（全体を Value にして dispatch）と dispatch_raw の両方で処理した結果
    #[test]
    fn ready_extracts_my_roles_and_channel_guilds() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (v_tx, _v_rx) = unbounded_channel();
        let tx = Tx {
            tx,
            ctx: crate::wake::Waker::default(),
        };
        let ready = json!({
            "user": { "id": "me" },
            "guilds": [
                { "id": "g1", "channels": [{ "id": "c1", "name": "x" }], "threads": [{ "id": "t1" }] },
                { "id": "g2", "channels": [], "members": [{ "user": { "id": "me" }, "roles": ["r2"] }] },
            ],
            "merged_members": [[{ "user_id": "me", "roles": ["r1"] }], []],
            "read_state": { "entries": [{ "id": "c1", "mention_count": 1 }] },
        });
        let raw = serde_json::value::RawValue::from_string(ready.to_string()).unwrap();
        dispatch_raw("READY", Some(&raw), &tx, &v_tx);
        let extra = rx
            .try_iter()
            .find_map(|e| match e {
                Event::ReadyExtra(v) => Some(v),
                _ => None,
            })
            .unwrap();
        assert_eq!(extra["my_roles"], json!({ "g1": ["r1"], "g2": ["r2"] }));
        assert_eq!(extra["channel_guild"], json!({ "c1": "g1", "t1": "g1" }));
        assert_eq!(extra["read_state"]["entries"][0]["mention_count"], 1);
    }

    type PathResult = (Option<i64>, Option<u64>, Vec<String>, Vec<String>);
    fn both_paths(text: &str) -> [PathResult; 2] {
        let run = |raw: bool| {
            let (tx, rx) = std::sync::mpsc::channel();
            let (v_tx, mut v_rx) = unbounded_channel();
            let tx = Tx {
                tx,
                ctx: crate::wake::Waker::default(),
            };
            let (seq, op) = if raw {
                let f: GatewayFrame = serde_json::from_str(text).unwrap();
                if f.op.as_u64() == Some(0) {
                    dispatch_raw(f.t.as_str().unwrap_or(""), f.d.as_deref(), &tx, &v_tx);
                }
                (f.s.as_i64(), f.op.as_u64())
            } else {
                let v: Value = serde_json::from_str(text).unwrap();
                let (seq, op) = (v["s"].as_i64(), v["op"].as_u64());
                if op == Some(0) {
                    let (t, d) = split_payload(v);
                    dispatch(&t, d, &tx, &v_tx);
                }
                (seq, op)
            };
            let events = rx.try_iter().map(|e| describe(&e)).collect();
            let mut voice = Vec::new();
            while let Ok(m) = v_rx.try_recv() {
                voice.push(match m {
                    VoiceMsg::State(v) => format!("State({v})"),
                    VoiceMsg::Server(v) => format!("Server({v})"),
                    _ => "other".into(),
                });
            }
            (seq, op, events, voice)
        };
        [run(false), run(true)]
    }

    /// dispatch_raw は従来の「全体を Value にしてから dispatch」と同じイベントを出す
    #[test]
    fn dispatch_raw_matches_value_dispatch() {
        let vs = json!({ "user_id": "7", "channel_id": "300", "session_id": "x", "self_mute": true, "deaf": false, "member": { "user": { "id": "7", "username": "seven" } } });
        let presence = json!({ "user": { "id": "7" }, "status": "idle", "activities": [{ "type": 4, "state": "休憩中", "emoji": { "name": "☕" } }, { "type": 0, "name": "game" }] });
        let guild = |id: Value, voice: Option<Value>| {
            let mut g = json!({ "id": id, "name": "g", "channels": [{ "id": "1", "name": "general", "type": 0, "permission_overwrites": [] }], "roles": [{ "id": "1", "name": "@everyone" }], "emojis": [], "member_count": 5 });
            if let Some(v) = voice {
                g["voice_states"] = v;
            }
            g
        };
        let frames = [
            json!({ "op": 0, "s": 1, "t": "READY", "d": { "v": 10, "user": { "id": "1" }, "guilds": [guild(json!("10"), Some(json!([vs]))), guild(json!("11"), None), guild(Value::Null, Some(json!([vs])))], "presences": [presence], "private_channels": [], "session_id": "s" } }),
            json!({ "op": 0, "s": 2, "t": "READY", "d": { "guilds": [guild(json!("10"), Some(json!([vs])))] } }),
            json!({ "op": 0, "s": 2, "t": "READY", "d": { "presences": [presence] } }),
            // 想定外の形は全体の解析に戻る
            json!({ "op": 0, "s": 3, "t": "READY", "d": { "guilds": null, "presences": [presence] } }),
            json!({ "op": 0, "s": 3, "t": "READY", "d": { "guilds": [null, guild(json!("12"), Some(json!([vs])))], "presences": "x" } }),
            json!({ "op": 0, "s": 3, "t": "READY", "d": { "guilds": [guild(json!(5), Some(json!({ "a": 1 })))] } }),
            json!({ "op": 0, "s": 3, "t": "READY", "d": [1, 2] }),
            json!({ "op": 0, "s": 4, "t": "READY_SUPPLEMENTAL", "d": { "merged_presences": { "friends": [presence], "guilds": [[presence], []] } } }),
            members_chunk(),
            json!({ "op": 0, "s": 5, "t": "PRESENCE_UPDATE", "d": presence }),
            json!({ "op": 0, "s": 6, "t": "VOICE_STATE_UPDATE", "d": vs }),
            json!({ "op": 0, "s": 7, "t": "VOICE_SERVER_UPDATE", "d": { "token": "t", "guild_id": "10", "endpoint": "e" } }),
            json!({ "op": 0, "s": 8, "t": "CALL_CREATE", "d": { "channel_id": "300", "ringing": ["1", "2"], "voice_states": [vs] } }),
            json!({ "op": 0, "s": 9, "t": "CALL_UPDATE", "d": { "channel_id": "300", "ringing": [] } }),
            json!({ "op": 0, "s": 10, "t": "CALL_DELETE", "d": { "channel_id": "300" } }),
            json!({ "op": 0, "s": 11, "t": "MESSAGE_CREATE", "d": { "id": "5", "channel_id": "300", "author": { "id": "7", "username": "seven" }, "content": "やあ <:pog:1>", "timestamp": "2026-11-05T10:00:00+00:00", "attachments": [], "embeds": [], "mentions": [] } }),
            json!({ "op": 0, "s": 12, "t": "MESSAGE_UPDATE", "d": { "channel_id": "300", "id": "5", "content": "x", "embeds": [{ "type": "image", "url": "u" }] } }),
            json!({ "op": 0, "s": 13, "t": "MESSAGE_DELETE", "d": { "channel_id": "300", "id": "5" } }),
            json!({ "op": 0, "s": 14, "t": "MESSAGE_DELETE", "d": null }),
            json!({ "op": 0, "s": 15, "t": "MESSAGE_CREATE" }),
            json!({ "op": 0, "s": 16, "t": "MESSAGE_CREATE", "d": { "id": 5 } }),
            json!({ "op": 0, "s": 17, "t": "TYPING_START", "d": { "channel_id": "300", "user_id": "7" } }),
            json!({ "op": 0, "s": 18, "t": "MESSAGE_REACTION_ADD", "d": { "emoji": { "name": "👍" } } }),
            json!({ "op": 0, "s": 19, "t": null, "d": {} }),
            json!({ "op": 11 }),
            json!({ "op": 10, "d": { "heartbeat_interval": 41250 } }),
            json!({ "op": "0", "s": "20", "t": "MESSAGE_DELETE", "d": { "channel_id": "300", "id": "5" } }),
        ];
        for f in frames {
            let text = f.to_string();
            let [old, new] = both_paths(&text);
            assert_eq!(old, new, "{}", &text[..text.len().min(200)]);
        }
        // 確認用: READY から実際にイベントが出ている
        let [old, _] = both_paths(&json!({ "op": 0, "s": 1, "t": "READY", "d": { "guilds": [guild(json!("10"), Some(json!([vs])))], "presences": [presence] } }).to_string());
        // Status・サーバーの情報（同梱プラグイン用）・VoiceStates・Presences と、チャンネル→サーバーの対応（ReadyExtra）
        assert_eq!(old.2.len(), 5, "{:?}", old.2);
    }

    /// 大きい READY（多数のサーバー・チャンネル・ロール・絵文字）と、使わない種類の処理時間
    /// cargo test --release bench_dispatch_raw -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_dispatch_raw() {
        let guilds: Vec<Value> = (0..100).map(|g| json!({
            "id": format!("{g}"), "name": format!("サーバー {g}"), "member_count": 1000,
            "channels": (0..50).map(|c| json!({ "id": format!("{g}{c}"), "name": format!("チャンネル{c}"), "type": c % 3, "position": c, "topic": "説明文".repeat(5), "permission_overwrites": [{ "id": "1", "type": 0, "allow": "0", "deny": "1024" }] })).collect::<Vec<_>>(),
            "roles": (0..30).map(|r| json!({ "id": format!("{g}{r}"), "name": format!("role{r}"), "color": r, "position": r, "permissions": "123456" })).collect::<Vec<_>>(),
            "emojis": (0..20).map(|e| json!({ "id": format!("{g}{e}"), "name": format!("emoji{e}"), "animated": false })).collect::<Vec<_>>(),
            "voice_states": [{ "user_id": format!("{g}"), "channel_id": format!("{g}1"), "self_mute": false }],
        })).collect();
        let ready = json!({ "op": 0, "s": 1, "t": "READY", "d": { "guilds": guilds, "presences": [], "private_channels": [] } }).to_string();
        let typing = json!({ "op": 0, "s": 2, "t": "TYPING_START", "d": { "channel_id": "300", "guild_id": "1", "user_id": "7", "timestamp": 1, "member": { "user": { "id": "7", "username": "seven", "avatar": "0123456789abcdef" }, "roles": ["1", "2"], "nick": null, "joined_at": "2024-01-01T00:00:00+00:00" } } }).to_string();
        let chunk = members_chunk().to_string();
        let s = sink();
        for (name, text, n) in [
            ("READY", &ready, 20),
            ("TYPING_START", &typing, 20000),
            ("GUILD_MEMBERS_CHUNK", &chunk, 100),
        ] {
            for raw in [false, true, false, true] {
                let start = std::time::Instant::now();
                for _ in 0..n {
                    if raw {
                        let f: GatewayFrame = serde_json::from_str(text).unwrap();
                        dispatch_raw(f.t.as_str().unwrap_or(""), f.d.as_deref(), &s.tx, &s.v_tx);
                    } else {
                        let v: Value = serde_json::from_str(text).unwrap();
                        let (t, d) = split_payload(v);
                        dispatch(&t, d, &s.tx, &s.v_tx);
                    }
                    s.rx.try_iter().for_each(drop);
                }
                println!(
                    "{name:<20} ({:5} KB) {}: {:.4} ms/件",
                    text.len() / 1024,
                    if raw { "dispatch_raw" } else { "Value全体  " },
                    start.elapsed().as_secs_f64() * 1000.0 / n as f64
                );
            }
        }
    }

    /// 保存済みトークンで（オフライン表示で）つなぎ、届くイベントの種類・量と、受信処理の時間を
    /// 従来（全体を Value に）と dispatch_raw で比べる
    /// LIVE_SECS=60 cargo test --release live_gateway_event_mix -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_gateway_event_mix() {
        let token =
            std::fs::read_to_string(dirs::config_dir().unwrap().join("riscord").join("token"))
                .unwrap()
                .trim()
                .to_string();
        let secs: u64 = std::env::var("LIVE_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(60);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let texts: Vec<String> = rt.block_on(async {
            let (ws, _) = tokio_tungstenite::connect_async(GATEWAY).await.unwrap();
            let (mut write, mut read) = ws.split();
            let mut inf = Inflater::new();
            let mut texts = Vec::new();
            let end = tokio::time::Instant::now() + Duration::from_secs(secs);
            let mut identified = false;
            let mut hb = tokio::time::interval(Duration::from_secs(40));
            loop {
                tokio::select! {
                    _ = tokio::time::sleep_until(end) => break,
                    _ = hb.tick(), if identified => { write.send(WsMsg::Text(json!({"op": 1, "d": null}).to_string().into())).await.unwrap(); }
                    m = read.next() => {
                        let m = m.unwrap().unwrap();
                        let text = match &m {
                            WsMsg::Text(t) => t.to_string(),
                            WsMsg::Binary(b) => match inf.push(b).unwrap() { Some(t) => t.to_string(), None => continue },
                            _ => continue,
                        };
                        texts.push(text);
                        if !identified {
                            let identify = json!({ "op": 2, "d": { "token": token, "properties": identify_properties(),
                                "presence": { "status": "invisible", "since": 0, "activities": [], "afk": false }, "compress": false } });
                            write.send(WsMsg::Text(identify.to_string().into())).await.unwrap();
                            identified = true;
                        }
                    }
                }
            }
            let _ = write.send(WsMsg::Close(None)).await;
            texts
        });
        let mut kinds: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
        for t in &texts {
            let v: Value = serde_json::from_str(t).unwrap();
            let k = v["t"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| format!("op{}", v["op"]));
            let e = kinds.entry(k).or_default();
            e.0 += 1;
            e.1 += t.len();
        }
        println!(
            "LIVE {secs} 秒で {} 件・{} KB",
            texts.len(),
            texts.iter().map(String::len).sum::<usize>() / 1024
        );
        for (k, (n, b)) in &kinds {
            println!("  {k:<28} {n:6} 件 {:8} KB 使う={}", b / 1024, handles(k));
        }
        let s = sink();
        for raw in [false, true, false, true] {
            let start = std::time::Instant::now();
            for t in &texts {
                if raw {
                    let f: GatewayFrame = serde_json::from_str(t).unwrap();
                    if f.op.as_u64() == Some(0) {
                        dispatch_raw(f.t.as_str().unwrap_or(""), f.d.as_deref(), &s.tx, &s.v_tx);
                    }
                } else {
                    let v: Value = serde_json::from_str(t).unwrap();
                    if v["op"].as_u64() == Some(0) {
                        let (t, d) = split_payload(v);
                        dispatch(&t, d, &s.tx, &s.v_tx);
                    }
                }
                s.rx.try_iter().for_each(drop);
            }
            println!(
                "LIVE 全件の解析+dispatch {}: {:.2} ms",
                if raw { "dispatch_raw" } else { "Value全体  " },
                start.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}
