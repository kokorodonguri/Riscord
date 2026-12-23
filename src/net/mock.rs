//! テスト用の、手元で動く Discord のまね（HTTP と Gateway）。実際の Discord にはつながない。
//! 同じスレッドの tokio で動かすので、仮想時間（start_paused）でも使える
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone, Debug)]
pub struct Seen {
    pub at: Instant,
    /// 「GET /path」
    pub line: String,
    pub body: Value,
    pub agent: String,
}

pub struct Http {
    pub base: String,
    pub seen: Arc<Mutex<Vec<Seen>>>,
}
impl Http {
    pub fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

#[derive(Default)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: String,
    pub delay: Duration,
}
pub fn reply(status: u16, body: &str) -> Reply {
    Reply {
        status,
        body: body.into(),
        ..Default::default()
    }
}
impl Reply {
    pub fn header(mut self, name: &'static str, value: impl ToString) -> Self {
        self.headers.push((name, value.to_string()));
        self
    }
    pub fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

/// answer は、届いたリクエストと何番目か（0 から）を受けて応答を返す。status 0 なら応答せずに切る
pub async fn http(answer: impl Fn(&Seen, usize) -> Reply + Send + Sync + 'static) -> Http {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (log, answer) = (seen.clone(), Arc::new(answer));
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (log, answer) = (log.clone(), answer.clone());
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let (head, body) = loop {
                    if socket.read_buf(&mut raw).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let text = String::from_utf8_lossy(&raw).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length: ")?
                                .parse()
                                .ok()
                        })
                        .unwrap_or(0usize);
                    if body.len() >= length {
                        break (head.to_owned(), body.to_owned());
                    }
                };
                let line = head.lines().next().unwrap_or_default();
                let seen = Seen {
                    at: Instant::now(),
                    line: line.trim_end_matches(" HTTP/1.1").to_owned(),
                    body: serde_json::from_str(&body).unwrap_or_default(),
                    agent: head
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("user-agent: ")
                                .map(String::from)
                        })
                        .unwrap_or_default(),
                };
                let n = {
                    let mut log = log.lock().unwrap();
                    log.push(seen.clone());
                    log.len() - 1
                };
                let r = answer(&seen, n);
                if !r.delay.is_zero() {
                    tokio::time::sleep(r.delay).await;
                }
                if r.status == 0 {
                    return;
                }
                let mut out = format!(
                    "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    r.status,
                    r.body.len()
                );
                for (k, v) in &r.headers {
                    out += &format!("{k}: {v}\r\n");
                }
                out += &format!("\r\n{}", r.body);
                let _ = socket.write_all(out.as_bytes()).await;
            });
        }
    });
    Http { base, seen }
}

/// Gateway の 1 接続の振る舞い
#[derive(Clone, Debug)]
pub struct Behave {
    /// identify / resume に READY / RESUMED を返す（false なら返さない）
    pub ready: bool,
    /// ハートビートに ACK を返す
    pub ack: bool,
    /// 最初のコマンドを受けてからこの時間で切る
    pub close_after: Option<Duration>,
    pub close_code: u16,
    /// RESUME に op 9（再開できない）を返す
    pub invalid: bool,
    /// この間隔で、ほかの人のメッセージを送り続ける
    pub chatter: Option<Duration>,
}
impl Default for Behave {
    fn default() -> Self {
        Self {
            ready: true,
            ack: true,
            close_after: None,
            close_code: 1006,
            invalid: false,
            chatter: None,
        }
    }
}

pub struct Gateway {
    pub url: String,
    /// （何本目の接続か, 時刻, 届いたもの）
    pub seen: Arc<Mutex<Vec<(usize, Instant, Value)>>>,
    pub connections: Arc<Mutex<Vec<Instant>>>,
    /// 同時につながっていた数の最大
    pub most: Arc<Mutex<(usize, usize)>>,
}
impl Gateway {
    pub fn ops(&self, op: u64) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|(_, _, v)| v["op"] == op).count()
    }
    pub fn sent(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
    pub fn connected(&self) -> usize {
        self.connections.lock().unwrap().len()
    }
}

pub async fn gateway(behave: impl Fn(usize) -> Behave + Send + 'static) -> Gateway {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let g = Gateway {
        url: format!("ws://{}/?v=10", listener.local_addr().unwrap()),
        seen: Default::default(),
        connections: Default::default(),
        most: Default::default(),
    };
    let (seen, connections, most) = (g.seen.clone(), g.connections.clone(), g.most.clone());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let n = {
                let mut c = connections.lock().unwrap();
                c.push(Instant::now());
                c.len() - 1
            };
            let (b, seen, most) = (behave(n), seen.clone(), most.clone());
            tokio::spawn(async move {
                {
                    let mut m = most.lock().unwrap();
                    m.0 += 1;
                    m.1 = m.1.max(m.0);
                }
                talk(n, b, socket, seen).await;
                most.lock().unwrap().0 -= 1;
            });
        }
    });
    g
}

async fn talk(
    n: usize,
    b: Behave,
    socket: tokio::net::TcpStream,
    seen: Arc<Mutex<Vec<(usize, Instant, Value)>>>,
) {
    // 小さい送信をまとめる待ち（実時間）が入ると、仮想時間だけが先に進んでしまう
    socket.set_nodelay(true).unwrap();
    let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await else {
        return;
    };
    let text = |v: Value| Message::Text(v.to_string().into());
    let hello = json!({"op": 10, "d": {"heartbeat_interval": 41250}});
    if ws.send(text(hello)).await.is_err() {
        return;
    }
    let mut seq = 0;
    let mut close_at: Option<Instant> = None;
    let mut chat = tokio::time::interval(b.chatter.unwrap_or(Duration::from_secs(1)));
    let mut ready = false;
    loop {
        let next = tokio::select! {
            m = ws.next() => m,
            _ = chat.tick(), if ready && b.chatter.is_some() => {
                seq += 1;
                let message = json!({"op": 0, "s": seq, "t": "MESSAGE_CREATE", "d": {
                    "id": (1000 + seq).to_string(), "channel_id": "10", "guild_id": "1", "content": "hi",
                    "author": {"id": "5", "username": "b"}, "timestamp": "2026-01-01T00:00:00+00:00",
                }});
                if ws.send(text(message)).await.is_err() {
                    return;
                }
                continue;
            }
            _ = tokio::time::sleep_until(close_at.unwrap_or_else(Instant::now)), if close_at.is_some() => {
                // 1006 はフレームなしで切れたことを表すので送れない
                if b.close_code != 1006 {
                    let frame = CloseFrame { code: b.close_code.into(), reason: "".into() };
                    let _ = ws.close(Some(frame)).await;
                }
                return;
            }
        };
        let v: Value = match next {
            Some(Ok(Message::Text(t))) => serde_json::from_str(&t).unwrap(),
            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
            _ => continue,
        };
        let op = v["op"].as_u64().unwrap_or_default();
        seen.lock().unwrap().push((n, Instant::now(), v));
        if matches!(op, 2 | 6) {
            close_at = b.close_after.map(|d| Instant::now() + d);
        }
        ready |= matches!(op, 2 | 6) && b.ready;
        seq += 1;
        let answer = match op {
            1 if b.ack => json!({"op": 11}),
            6 if b.invalid => json!({"op": 9, "d": false}),
            6 if b.ready => json!({"op": 0, "s": seq, "t": "RESUMED", "d": {}}),
            2 if b.ready => json!({"op": 0, "s": seq, "t": "READY", "d": {
                "session_id": "s",
                "user": {"id": "9"},
                "guilds": [{
                    "id": "1",
                    "properties": {"owner_id": "5"},
                    "roles": [{"id": "1", "name": "@everyone", "permissions": "1024"}],
                    "channels": [{"id": "10", "type": 0, "name": "c"}],
                }],
                "merged_members": [[{"user_id": "9", "roles": []}]],
            }}),
            _ => continue,
        };
        if ws.send(text(answer)).await.is_err() {
            return;
        }
    }
}
