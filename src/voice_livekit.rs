//! Fluxer のボイスチャット（LiveKit）。src/voice.rs の子モジュールで、マイク・スピーカー（AudioIo）、
//! ゲイン・音声検出・ノイズ抑制・プッシュトゥトーク（VoiceCtl）、効果音のミックスは Discord と同じものを使う。
//!
//! 流れ: ゲートウェイの op 4 → VOICE_SERVER_UPDATE（endpoint・token）→ LiveKit のルームに入る →
//! マイクの音を NativeAudioSource で送り、ほかの人の音声トラックを NativeAudioStream で受けて混ぜる。
//! 参加者の identity は「user_{ユーザーID}_{接続ID}」（docs.fluxer.com /voice/）
use super::*;
use anyhow::bail;

use livekit::e2ee::key_provider::{KeyProvider, KeyProviderOptions};
use livekit::e2ee::{E2eeOptions, EncryptionType};
use livekit::prelude::*;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::prelude::{AudioFrame, AudioSourceOptions, RtcAudioSource};

/// ルームにつながるまで待つ長さ
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// マイクの音を送る単位（10ms・ステレオ）
const SEND_CHUNK: usize = 480 * 2;
/// 人ごとの受信をためておく上限（遅れが積もらないように）
const USER_MAX: usize = FRAME * 8;
/// 受信がこれだけたまってから流し始める（途切れにくくする）
const USER_START: usize = FRAME * 2;

/// identity（user_{id}_{接続ID}）からユーザー ID を取り出す
pub fn user_of(identity: &str) -> Option<&str> {
    let rest = identity.strip_prefix("user_")?;
    let id = rest.split('_').next()?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

/// ほかの人の音（ユーザー ID → 48 kHz ステレオ）。流し始めたかどうかも持つ
#[derive(Default)]
struct Incoming {
    users: Mutex<HashMap<String, (VecDeque<f32>, bool)>>,
}

type Connected = (Room, tokio::sync::mpsc::UnboundedReceiver<RoomEvent>);

pub struct LkSession {
    ctl: Arc<VoiceCtl>,
    mic: Arc<Ring>,
    out: Arc<Ring>,
    io: Option<AudioIo>,
    /// leave で止めた音声スレッド（次に開く前に終わるのを待つ）
    closing: Option<std::thread::JoinHandle<()>>,
    /// begin_connect の future がつながったルームを置く所。finish_connect が受け取る
    slot: Arc<Mutex<Option<Connected>>>,
    room: Option<Arc<Room>>,
    track: Option<LocalAudioTrack>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    incoming: Arc<Incoming>,
    /// マイクの音を送るか（音声検出・ミュートの結果）
    sending: Arc<AtomicBool>,
    muted: bool,
    mix: Vec<f32>,
    talking: HashSet<String>,
}

impl LkSession {
    pub fn new(ctl: Arc<VoiceCtl>) -> Self {
        LkSession {
            ctl,
            mic: Arc::new(Ring::default()),
            out: Arc::new(Ring::default()),
            io: None,
            closing: None,
            slot: Arc::new(Mutex::new(None)),
            room: None,
            track: None,
            tasks: Vec::new(),
            incoming: Arc::new(Incoming::default()),
            sending: Arc::new(AtomicBool::new(false)),
            muted: true,
            mix: Vec::with_capacity(FRAME),
            talking: HashSet::new(),
        }
    }

    /// ルームへの接続を始め、つながるまで待つ future を返す（self は借りない）。
    /// Ok で終わったら finish_connect を呼ぶ
    pub fn begin_connect(
        &mut self,
        endpoint: &str,
        token: &str,
        e2ee_key: Option<&str>,
    ) -> Result<impl std::future::Future<Output = Result<()>> + Send + 'static> {
        if !(endpoint.starts_with("wss://") || endpoint.starts_with("ws://")) || token.is_empty() {
            bail!(
                "{}",
                tr!(
                    "ボイスサーバーの接続先が正しくありません",
                    "The voice server address is invalid",
                    "语音服务器地址无效"
                )
            );
        }
        let mut options = RoomOptions::default();
        options.auto_subscribe = true;
        options.adaptive_stream = false;
        options.dynacast = false;
        // 通話を暗号化するチャンネルでは、サーバーが配る鍵を全員で共有する（LiveKit の共有鍵）
        if let Some(key) = e2ee_key.filter(|k| !k.is_empty()) {
            options.encryption = Some(E2eeOptions {
                encryption_type: EncryptionType::Gcm,
                key_provider: KeyProvider::with_shared_key(
                    KeyProviderOptions::default(),
                    key.as_bytes().to_vec(),
                ),
            });
        }
        *self.slot.lock().unwrap() = None;
        let slot = self.slot.clone();
        let (endpoint, token) = (endpoint.to_string(), token.to_string());
        // 前の通話の音声スレッドが止まりきるのを待つ（デバイスを取り合わない）
        let closing = if self.io.is_none() {
            self.closing.take()
        } else {
            None
        };
        Ok(async move {
            if let Some(t) = closing {
                let _ = tokio::task::spawn_blocking(move || t.join()).await;
            }
            let connected =
                tokio::time::timeout(CONNECT_TIMEOUT, Room::connect(&endpoint, &token, options))
                    .await
                    .map_err(|_| {
                        anyhow!(
                            "{}",
                            tr!(
                                "ボイスサーバーにつながりませんでした（時間切れ）",
                                "Couldn't reach the voice server (timed out)",
                                "无法连接到语音服务器（超时）"
                            )
                        )
                    })??;
            *slot.lock().unwrap() = Some(connected);
            Ok(())
        })
    }

    /// つながったあとに呼ぶ。音声を開き、マイクを公開して、ほかの人の音を受け始める
    pub fn finish_connect(&mut self) {
        let Some((room, events)) = self.slot.lock().unwrap().take() else {
            return;
        };
        let room = Arc::new(room);
        self.mic.clear();
        self.out.clear();
        self.incoming.users.lock().unwrap().clear();
        self.ctl.set_in_call(true);
        if self.io.is_none() {
            self.io = Some(AudioIo::start(
                self.ctl.clone(),
                self.mic.clone(),
                Some(self.out.clone()),
            ));
        }
        // マイク: 最初はミュートで公開し、音声検出が開いたら外す
        let source = NativeAudioSource::new(AudioSourceOptions::default(), RATE, 2, 100);
        let track = LocalAudioTrack::create_audio_track(
            "microphone",
            RtcAudioSource::Native(source.clone()),
        );
        track.mute();
        self.track = Some(track.clone());
        self.muted = true;
        self.sending.store(false, Relaxed);
        {
            let room = room.clone();
            self.tasks.push(tokio::spawn(async move {
                let opts = TrackPublishOptions {
                    source: TrackSource::Microphone,
                    ..Default::default()
                };
                if let Err(e) = room
                    .local_participant()
                    .publish_track(LocalTrack::Audio(track), opts)
                    .await
                {
                    eprintln!("Fluxer: マイクを公開できませんでした: {e}");
                }
            }));
        }
        // マイクの音を 10ms ずつ送る
        {
            let (mic, sending) = (self.mic.clone(), self.sending.clone());
            self.tasks.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(10));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut chunk = vec![0i16; SEND_CHUNK];
                loop {
                    tick.tick().await;
                    if !sending.load(Relaxed) {
                        continue;
                    }
                    // たまっている分は続けて送る（遅れを積もらせない）
                    loop {
                        {
                            let mut b = mic.buf.lock().unwrap();
                            if b.len() < SEND_CHUNK {
                                break;
                            }
                            for (d, s) in chunk.iter_mut().zip(b.drain(..SEND_CHUNK)) {
                                *d = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                            }
                        }
                        let frame = AudioFrame {
                            data: std::borrow::Cow::Borrowed(&chunk),
                            sample_rate: RATE,
                            num_channels: 2,
                            samples_per_channel: (SEND_CHUNK / 2) as u32,
                        };
                        if source.capture_frame(&frame).await.is_err() {
                            break;
                        }
                    }
                }
            }));
        }
        // ルームの出来事: ほかの人の音声トラックを受ける
        {
            let incoming = self.incoming.clone();
            let mut events = events;
            self.tasks.push(tokio::spawn(async move {
                let mut readers: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
                while let Some(ev) = events.recv().await {
                    match ev {
                        RoomEvent::TrackSubscribed {
                            track: RemoteTrack::Audio(audio),
                            publication,
                            participant,
                        } => {
                            let Some(user) =
                                user_of(participant.identity().as_str()).map(String::from)
                            else {
                                continue;
                            };
                            let incoming = incoming.clone();
                            let mut stream =
                                NativeAudioStream::new(audio.rtc_track(), RATE as i32, 2);
                            let sid = publication.sid().to_string();
                            let task = tokio::spawn(async move {
                                use futures_util::StreamExt as _;
                                while let Some(frame) = stream.next().await {
                                    let mut users = incoming.users.lock().unwrap();
                                    let (q, _) = users.entry(user.clone()).or_default();
                                    // 2ch で届くよう頼んでいるが、念のため 1ch なら両耳に広げる
                                    if frame.num_channels == 1 {
                                        for &s in frame.data.iter() {
                                            let v = s as f32 / 32768.0;
                                            q.push_back(v);
                                            q.push_back(v);
                                        }
                                    } else {
                                        q.extend(frame.data.iter().map(|&s| s as f32 / 32768.0));
                                    }
                                    let over = q.len().saturating_sub(USER_MAX);
                                    q.drain(..over);
                                }
                            });
                            if let Some(old) = readers.insert(sid, task) {
                                old.abort();
                            }
                        }
                        RoomEvent::TrackUnsubscribed {
                            publication,
                            participant,
                            ..
                        } => {
                            if let Some(t) = readers.remove(&publication.sid().to_string()) {
                                t.abort();
                            }
                            if let Some(user) = user_of(participant.identity().as_str()) {
                                incoming.users.lock().unwrap().remove(user);
                            }
                        }
                        RoomEvent::ParticipantDisconnected(p) => {
                            if let Some(user) = user_of(p.identity().as_str()) {
                                incoming.users.lock().unwrap().remove(user);
                            }
                        }
                        RoomEvent::Disconnected { reason } => {
                            eprintln!("Fluxer: ボイスサーバーから切断されました: {reason:?}");
                            break;
                        }
                        _ => {}
                    }
                }
                for (_, t) in readers {
                    t.abort();
                }
            }));
        }
        self.room = Some(room);
    }

    pub fn leave(&mut self) {
        for t in self.tasks.drain(..) {
            t.abort();
        }
        self.track = None;
        if let Some(room) = self.room.take() {
            tokio::spawn(async move {
                let _ = room.close().await;
            });
        }
        *self.slot.lock().unwrap() = None;
        if let Some(mut io) = self.io.take() {
            self.closing = io.stop();
        }
        self.ctl.set_in_call(false);
        self.ctl.speaking.lock().unwrap().clear();
        self.incoming.users.lock().unwrap().clear();
        self.talking.clear();
        self.sending.store(false, Relaxed);
        self.ctl.transmitting.store(false, Relaxed);
    }

    /// 20ms ごとに呼ぶ: 送信のオンオフと、受けた音の混ぜ合わせ
    pub fn tick(&mut self) {
        if self.io.is_none() {
            return;
        }
        let open = self.ctl.gate();
        if open == self.muted {
            self.muted = !open;
            if let Some(t) = &self.track {
                if open {
                    t.unmute();
                } else {
                    t.mute();
                }
            }
            self.sending.store(open, Relaxed);
            self.ctl.transmitting.store(open, Relaxed);
            self.ctl.repaint();
        }
        if !open {
            // 送っていない間のマイク音は捨てる（再開時に古い音が出ないように）
            self.mic.clear();
        }
        self.mix.clear();
        self.mix.resize(FRAME, 0.0);
        let mut talking = HashSet::new();
        let mut any = false;
        {
            let mut users = self.incoming.users.lock().unwrap();
            for (user, (q, started)) in users.iter_mut() {
                // ためてから流し始め、尽きたらまたためる
                if !*started {
                    if q.len() < USER_START {
                        continue;
                    }
                    *started = true;
                }
                if q.len() < FRAME {
                    *started = false;
                    continue;
                }
                let mut energy = 0f32;
                for (m, v) in self.mix.iter_mut().zip(q.drain(..FRAME)) {
                    *m += v;
                    energy += v * v;
                }
                any = true;
                if (energy / FRAME as f32).sqrt() > 0.003 {
                    talking.insert(user.clone());
                }
            }
        }
        let effects = self.ctl.mix_effects(&mut self.mix);
        if any || effects {
            self.out.push(&self.mix, OUT_MAX);
        }
        if talking != self.talking {
            self.talking = talking.clone();
            let mut cur = self.ctl.speaking.lock().unwrap();
            if self.ctl.in_call.load(Relaxed) {
                *cur = talking;
                drop(cur);
                self.ctl.repaint();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_gives_the_user_id() {
        assert_eq!(user_of("user_123_abc"), Some("123"));
        assert_eq!(user_of("user_123"), Some("123"));
        assert_eq!(user_of("m:123"), None);
        assert_eq!(user_of("user__x"), None);
        assert_eq!(user_of("user_12a_x"), None);
    }

    #[test]
    fn received_audio_is_buffered_then_mixed() {
        let ctl = Arc::new(VoiceCtl::default());
        let mut s = LkSession::new(ctl.clone());
        // 音声を開いたことにする（本物のデバイスは開かない）
        s.io = Some(AudioIo {
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        });
        ctl.set_in_call(true);
        s.incoming.users.lock().unwrap().insert(
            "7".into(),
            (std::iter::repeat_n(0.25, FRAME).collect(), false),
        );
        // 1 フレーム分だけではまだ流さない
        s.tick();
        assert!(s.out.buf.lock().unwrap().is_empty());
        s.incoming
            .users
            .lock()
            .unwrap()
            .get_mut("7")
            .unwrap()
            .0
            .extend(std::iter::repeat_n(0.25, FRAME * 2));
        s.tick();
        assert_eq!(s.out.buf.lock().unwrap().len(), FRAME);
        assert!(ctl.speaking.lock().unwrap().contains("7"), "話している印");
        s.io = None;
    }
}
