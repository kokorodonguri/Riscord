//! 既読・未読の記録と、通知・ミュートの設定（app.rs から分けたもの）

use super::*;

/// 既読として送った位置
#[derive(Clone, Debug, PartialEq)]
pub struct Acked {
    pub message_id: String,
    pub succeeded: bool,
}

/// 開いたときに隠した未読の印（unread の値, mention_counts の値）
pub type HiddenReadMarks = (Option<Option<String>>, Option<(Option<String>, u32)>);

/// Channel read markers, acknowledgements and retry state.
#[derive(Default)]
pub struct ReadState {
    /// 未読チャンネルと所属サーバー（DM は None）
    pub unread: HashMap<String, Option<String>>,
    /// 最後に既読を送ったメッセージと成功状態
    pub acked: HashMap<String, Acked>,
    /// 開いたときに隠した印。既読失敗時は復元する
    pub hidden_read_marks: HashMap<String, HiddenReadMarks>,
    /// API エラー後の再試行時刻
    pub ack_retry_at: HashMap<String, std::time::Instant>,
    /// 既読を続けて送れなかった回数
    pub ack_failures: HashMap<String, u32>,
    /// 既読通知の送信間隔を制限するための時刻
    pub last_ack: Option<std::time::Instant>,
    /// チャンネルごとのメンション数と所属サーバー
    pub mention_counts: HashMap<String, (Option<String>, u32)>,
    /// 公式クライアントから取得した既読位置
    pub channel_read_rank: HashMap<String, (u64, u64)>,
}

impl ReadState {
    /// 開いたチャンネルの未読とメンションの印を先に消す。既読通知が失敗したら restore_read_marks で戻す。
    /// フォーラムやボイス、過去を表示中のチャンネルなど、すぐには既読通知を送れない場合も印は消える
    pub(super) fn hide_read_marks(&mut self, channel_id: &str) {
        let unread = self.unread.remove(channel_id);
        let mention = self.mention_counts.remove(channel_id);
        if unread.is_none() && mention.is_none() {
            return;
        }
        let e = self
            .hidden_read_marks
            .entry(channel_id.to_string())
            .or_default();
        if e.0.is_none() {
            e.0 = unread;
        }
        if e.1.is_none() {
            e.1 = mention;
        }
    }

    pub(super) fn restore_read_marks(&mut self, channel_id: &str) {
        let Some((unread, mention)) = self.hidden_read_marks.remove(channel_id) else {
            return;
        };
        if let Some(u) = unread {
            self.unread.entry(channel_id.to_string()).or_insert(u);
        }
        if let Some(m) = mention {
            self.mention_counts
                .entry(channel_id.to_string())
                .or_insert(m);
        }
    }
}

/// サーバーごとの自分の通知設定
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GuildSettings {
    /// ミュートの指定（期限は mute_end。ミュート中かは is_muted で見る）
    pub muted: bool,
    /// 期限付きミュートの終わり。期限を過ぎたら、設定イベントが届かなくても解けたものとする
    pub mute_end: Option<DateTime<chrono::Utc>>,
    /// 0 = すべてのメッセージ、1 = @メンションのみ、2 = なし、3 = サーバーの既定
    pub notifications: u8,
    /// ミュートしているチャンネル・カテゴリ（channel_overrides から。読んだ時点で期限切れのものは除く）。
    /// ミュート中かは channel_muted で見る（期限付きのものがあるため）
    pub muted_channels: HashSet<String>,
    /// muted_channels のうち期限付きのものの終わり
    pub channel_mute_end: HashMap<String, DateTime<chrono::Utc>>,
    /// チャンネル・カテゴリごとの通知（0 = すべて、1 = @メンションのみ、2 = なし。3 = 上書きなしは入れない）
    pub channel_notifications: HashMap<String, u8>,
    /// @everyone / @here を通知しない
    pub suppress_everyone: bool,
    /// ロールへのメンションを通知しない
    pub suppress_roles: bool,
}

/// mute_config の期限
fn mute_end(v: &serde_json::Value) -> Option<DateTime<chrono::Utc>> {
    v["mute_config"]["end_time"]
        .as_str()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&chrono::Utc))
}

/// mute_config の期限を過ぎていれば、ミュートは解けている
fn mute_active(v: &serde_json::Value) -> bool {
    v["muted"].as_bool().unwrap_or(false) && mute_end(v).is_none_or(|end| end >= chrono::Utc::now())
}

impl GuildSettings {
    /// サーバー（DM_SETTINGS_KEY なら DM 全体）がいまミュート中か
    pub fn is_muted(&self) -> bool {
        self.muted && self.mute_end.is_none_or(|end| end >= chrono::Utc::now())
    }

    /// チャンネル・カテゴリ（DM なら DM）がいまミュート中か
    pub fn channel_muted(&self, id: &str) -> bool {
        self.muted_channels.contains(id)
            && self
                .channel_mute_end
                .get(id)
                .is_none_or(|end| *end >= chrono::Utc::now())
    }

    /// user_guild_settings の1件から（サーバーID, 設定）。DM の分（guild_id が null）は DM_SETTINGS_KEY で返す
    pub fn parse(v: &serde_json::Value) -> Option<(String, GuildSettings)> {
        // キーそのものが無い（空の応答など）ときは設定として扱わない。null だけが DM の分
        let gid = match v.get("guild_id")? {
            serde_json::Value::Null => DM_SETTINGS_KEY.to_string(),
            g => g.as_str()?.to_string(),
        };
        let muted = mute_active(v);
        let notifications = v["message_notifications"].as_u64().unwrap_or(3).min(3) as u8;
        // 配列のことも、チャンネル ID をキーにしたオブジェクトのこともある
        let overrides = &v["channel_overrides"];
        let overrides: Vec<_> = overrides
            .as_array()
            .map(|a| a.iter().collect::<Vec<_>>())
            .or_else(|| overrides.as_object().map(|o| o.values().collect()))
            .unwrap_or_default();
        let mut muted_channels = HashSet::new();
        let mut channel_mute_end = HashMap::new();
        let mut channel_notifications = HashMap::new();
        for o in overrides {
            let Some(id) = o["channel_id"].as_str() else {
                continue;
            };
            if mute_active(o) {
                muted_channels.insert(id.to_owned());
                if let Some(end) = mute_end(o) {
                    channel_mute_end.insert(id.to_owned(), end);
                }
            }
            if let Some(n) = o["message_notifications"].as_u64().filter(|n| *n < 3) {
                channel_notifications.insert(id.to_owned(), n as u8);
            }
        }
        Some((
            gid,
            GuildSettings {
                muted,
                mute_end: mute_end(v).filter(|_| muted),
                notifications,
                muted_channels,
                channel_mute_end,
                channel_notifications,
                suppress_everyone: v["suppress_everyone"].as_bool().unwrap_or(false),
                suppress_roles: v["suppress_roles"].as_bool().unwrap_or(false),
            },
        ))
    }
}

impl App {
    /// DM 全体、またはその DM がミュートされているか
    pub(super) fn dm_muted(&self, channel_id: &str) -> bool {
        self.guild_settings
            .get(DM_SETTINGS_KEY)
            .is_some_and(|s| s.is_muted() || s.channel_muted(channel_id))
    }

    /// 未読チャンネルを持つサーバー（DM は None）。サーバーごとに未読全体をなめないよう1回で集める。
    /// ミュートしたサーバー・チャンネル・DM の未読は数えない（公式と同じく、レールに印を付けない）
    pub fn unread_guilds(&self) -> HashSet<Option<&str>> {
        self.read_state
            .unread
            .iter()
            .filter(|(cid, g)| !self.unread_muted(cid, g.as_deref()))
            .map(|(_, g)| g.as_deref())
            .collect()
    }

    /// 未読のチャンネルがミュート中か（サーバーごと・チャンネル・カテゴリ・スレッドの親）
    pub(super) fn unread_muted(&self, channel_id: &str, guild_id: Option<&str>) -> bool {
        let Some(gid) = guild_id else {
            return self.dm_muted(channel_id);
        };
        let Some(set) = self.guild_settings.get(gid) else {
            return false;
        };
        if set.is_muted() {
            return true;
        }
        // ミュートしたチャンネルが無ければ、チャンネルを探しに行かない（毎フレーム呼ばれる）
        if set.muted_channels.is_empty() {
            return false;
        }
        if set.channel_muted(channel_id) {
            return true;
        }
        self.channel_muted_by_parent(gid, channel_id)
    }

    /// チャンネルの通知のレベル（0 = すべて、1 = @メンションのみ、2 = なし）。
    /// チャンネル → （スレッドなら親チャンネル）→ カテゴリの上書き、サーバーの設定、サーバーの既定の順に見る
    pub(super) fn notification_level(&self, guild_id: &str, channel_id: &str) -> u8 {
        let set = self.guild_settings.get(guild_id);
        let mut id = Some(channel_id.to_owned());
        // チャンネル → 親（スレッドの親チャンネル、チャンネルのカテゴリ）→ その親、と最大 3 段たどる
        for _ in 0..3 {
            let Some(cid) = id.take() else { break };
            if let Some(n) = set.and_then(|s| s.channel_notifications.get(&cid)) {
                return *n;
            }
            id = self
                .find_guild_channel(guild_id, &cid)
                .and_then(|c| c.parent_id.clone());
        }
        match set.map_or(3, |s| s.notifications) {
            3 => self
                .guild_info
                .get(guild_id)
                .and_then(|i| i.default_notifications)
                // 分からなければ、多くのサーバーと同じ @メンションのみ
                .unwrap_or(1),
            n => n,
        }
    }

    /// チャンネルがミュートか。カテゴリと、スレッドなら親チャンネルとそのカテゴリーも見る
    pub(super) fn channel_muted_by_parent(&self, guild_id: &str, channel_id: &str) -> bool {
        let Some(channel) = self.find_guild_channel(guild_id, channel_id) else {
            return false;
        };
        if self.is_channel_muted(guild_id, channel) {
            return true;
        }
        channel.is_thread()
            && channel
                .parent_id
                .as_deref()
                .and_then(|p| self.find_guild_channel(guild_id, p))
                .is_some_and(|parent| self.is_channel_muted(guild_id, parent))
    }
}
