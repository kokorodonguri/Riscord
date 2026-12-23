//! BetterDiscord 由来の同梱プラグインのうち、本体側で行う部分（送信・入力中・受信イベント）。
//! 各機能は `self.plugins.on("<id>")` のときだけ働く。設定は `plugins.options(id)`（_lib.lua の settings）
use super::*;

/// 本文を limit（UTF-16 の単位）以下に分ける。改行・空白の位置で切れるならそこで切る。
/// コードブロックの途中で切ったときは、閉じてから次の部分で開き直す
pub fn split_message(text: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(16);
    // limit - 4（閉じる ``` の分）に収まる最後の位置まで
    let budget = limit - 4;
    let mut parts = Vec::new();
    let mut rest = text.to_string();
    let mut reopen: Option<String> = None;
    // 開き直しで先へ進めなくなったら、以後は開き直さずにそのまま切る
    let mut no_reopen = false;
    // 念のための回数の上限（1 回で少なくとも 1 文字は進む）
    let mut rounds = text.chars().count() + 8;
    while !rest.is_empty() {
        let before = rest.len();
        let reopened = match reopen.take() {
            Some(fence) if !no_reopen => {
                rest = format!("{fence}\n{rest}");
                true
            }
            _ => false,
        };
        if message_text_len(&rest) <= limit || rounds == 0 {
            parts.push(std::mem::take(&mut rest));
            break;
        }
        rounds -= 1;
        let mut used = 0usize;
        let mut cut = 0usize;
        for (i, c) in rest.char_indices() {
            let w = c.len_utf16();
            if used + w > budget {
                break;
            }
            used += w;
            cut = i + c.len_utf8();
        }
        if cut == 0 {
            // 1 文字も入らない（limit は 16 以上なので起きないはず）
            cut = rest.chars().next().map_or(rest.len(), char::len_utf8);
        }
        let head = &rest[..cut];
        let at = head
            .rfind('\n')
            .filter(|&i| i > cut / 2)
            .or_else(|| head.rfind(' ').filter(|&i| i > cut / 2))
            .map(|i| i + 1)
            .unwrap_or(cut);
        let mut part = rest[..at].trim_end_matches('\n').to_string();
        let tail = rest[at..].to_string();
        if reopened && tail.len() >= before {
            // 開き直した ``` の分しか進んでいない。開き直しをやめて切り直す
            no_reopen = true;
            rest = rest.split_off(rest.find('\n').map_or(0, |i| i + 1));
            continue;
        }
        if let Some(open) = open_fence(&part) {
            part.push_str("\n```");
            reopen = Some(open);
        }
        if !part.trim().is_empty() {
            parts.push(part);
        }
        rest = tail;
    }
    parts
}

/// part の終わりでコードブロックが開いたままなら、開き直すときの ``` と言語名を返す。
/// 同じ行に ``` が対になって入っている行は開き・閉じに数えない
fn open_fence(part: &str) -> Option<String> {
    let mut open: Option<String> = None;
    for line in part.lines() {
        let t = line.trim_start();
        if !t.starts_with("```") || t.matches("```").count() % 2 == 0 {
            continue;
        }
        open = match open {
            Some(_) => None,
            None => {
                // 言語名は英数字（と + - # _ .）だけの 20 文字まで。それ以外は ``` だけで開き直す
                let lang = t[3..].trim_end();
                let ok = !lang.is_empty()
                    && lang.len() <= 20
                    && lang
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+-#_.".contains(c));
                Some(if ok {
                    format!("```{lang}")
                } else {
                    "```".into()
                })
            }
        };
    }
    open
}

impl App {
    /// 送信前に、同梱プラグインの指定（分割・@silent・メンションの扱い）を集める。
    /// 分割したときは content を最後の部分にし、前の部分を extra.before に入れる
    pub fn plugin_send_extra(&self, content: &mut String, replying: bool) -> net::SendExtra {
        send_extra(
            &self.plugins,
            self.me.as_ref().and_then(|u| u.premium_type),
            content,
            replying,
        )
    }
}

/// PeekMessageLinks が同時に読みに行く数。残りは、前の結果が届いたあとの描画で頼む
const MAX_PEEK_REQUESTS: usize = 2;

pub fn send_extra(
    p: &crate::plugins::Plugins,
    premium: Option<u8>,
    content: &mut String,
    replying: bool,
) -> net::SendExtra {
    {
        let mut extra = net::SendExtra::default();
        if let Some(rest) = content.strip_prefix("@silent ") {
            *content = rest.to_string();
            extra.flags |= 4096;
        }
        if replying && p.on("no-reply-ping") {
            let am = extra.allowed_mentions.get_or_insert_with(
                || serde_json::json!({ "parse": ["users", "roles", "everyone"] }),
            );
            am["replied_user"] = serde_json::json!(false);
        }
        if p.on("split-large-messages") {
            let limit = message_text_limit(premium);
            if message_text_len(content) > limit {
                let mut parts = split_message(content, limit);
                *content = parts.pop().unwrap_or_default();
                extra.before = parts;
            }
        }
        extra
    }
}

impl App {
    /// 入力欄に 1 文字打たれた（Extended Typing Sounds）
    pub fn compose_key(&mut self) {
        if self.plugins.on("extended-typing-sounds") {
            let kind = self.plugins.opt_str("extended-typing-sounds", "sound");
            let name = match kind.as_str() {
                "2" => "key2",
                "3" => "key3",
                _ => "key",
            };
            let volume = self
                .plugins
                .opt_f64("extended-typing-sounds", "volume")
                .unwrap_or(60.0) as f32
                / 100.0;
            crate::sound::play(name, volume);
        }
    }

    /// 文字数の上限を超えても送れる（SplitLargeMessages）
    pub fn can_send_long(&self) -> bool {
        self.plugins.on("split-large-messages")
    }

    /// 入力欄に文字が打たれた。「入力中…」を 8 秒おきに送る（InvisibleTyping が動いていれば送らない）
    pub fn compose_typed(&mut self) {
        let Some(channel) = self.sel_channel.clone() else {
            return;
        };
        if self.input.trim().is_empty()
            || self.input.starts_with('/')
            || self.plugins.on("invisible-typing")
            || self.editing.is_some()
        {
            return;
        }
        let now = std::time::Instant::now();
        if self
            .typing_sent
            .as_ref()
            .is_some_and(|(c, t)| *c == channel && now.duration_since(*t).as_secs() < 8)
        {
            return;
        }
        self.typing_sent = Some((channel.clone(), now));
        self.api(net::ApiCall::Typing(channel));
    }
}

impl App {
    /// TYPING_START: 入力中の人を覚えて（10 秒で消える）、プラグインに知らせる
    pub fn on_typing_start(&mut self, d: &serde_json::Value) {
        let debug = net::debug_typing();
        let (Some(channel), Some(user)) = (d["channel_id"].as_str(), d["user_id"].as_str()) else {
            if debug {
                eprintln!("[typing] app: no channel_id/user_id");
            }
            return;
        };
        if self.me.as_ref().is_some_and(|me| me.id == user) {
            if debug {
                eprintln!("[typing] app: skipped (me) channel={channel}");
            }
            return;
        }
        let name = d["member"]["nick"]
            .as_str()
            .or_else(|| d["member"]["user"]["global_name"].as_str())
            .or_else(|| d["member"]["user"]["username"].as_str())
            .map(str::to_owned)
            .or_else(|| self.user_name(user))
            .unwrap_or_else(|| user.to_owned());
        let now = std::time::Instant::now();
        let list = self.typing.entry(channel.to_owned()).or_default();
        list.retain(|(u, _, t)| u != user && now.duration_since(*t).as_secs() < 10);
        list.push((user.to_owned(), name.clone(), now));
        if debug {
            eprintln!(
                "[typing] app: stored {name} in channel={channel} (selected={:?})",
                self.sel_channel
            );
        }
        self.repaint_after(std::time::Duration::from_secs(10));
        self.plugins
            .hook("on_typing", &[channel.into(), user.into(), name.into()]);
    }

    /// いまそのチャンネルで入力中の人の表示名（10 秒以内に届いたものだけ、届いた順）
    pub fn typing_names(&self, channel: &str) -> Vec<String> {
        let now = std::time::Instant::now();
        self.typing
            .get(channel)
            .into_iter()
            .flatten()
            .filter(|(_, _, t)| now.duration_since(*t).as_secs() < 10)
            .map(|(_, name, _)| name.clone())
            .collect()
    }

    /// その人がメッセージを送ったら「入力中」から外す
    pub fn typing_stopped(&mut self, channel: &str, user: &str) {
        if let Some(list) = self.typing.get_mut(channel) {
            list.retain(|(u, _, _)| u != user);
        }
    }

    /// ユーザーの表示名（知っていれば）
    pub fn user_name(&self, user_id: &str) -> Option<String> {
        if let Some(f) = self
            .friends
            .relationships
            .iter()
            .find(|f| f.user.id == user_id)
        {
            return Some(f.user.display().to_owned());
        }
        self.members
            .values()
            .flatten()
            .find(|m| m.user.as_ref().is_some_and(|u| u.id == user_id))
            .map(|m| m.display().to_owned())
    }

    /// 少数のプレゼンスの変化をプラグインへ（on_presence(user_id, 前の状態, 今の状態, アクティビティ)）
    pub fn plugin_presence_changes(&mut self, list: &[(String, crate::model::Presence)]) {
        // 名前探しは全サーバーのメンバーをなめるので、受け取るプラグインが無ければ何もしない
        if !self.plugins.has_hook("on_presence") {
            return;
        }
        for (id, p) in list {
            let old = self
                .presences
                .get(id)
                .map(|o| o.status.clone())
                .unwrap_or_else(|| "offline".into());
            if old == p.status {
                continue;
            }
            let name = self.user_name(id).unwrap_or_default();
            self.plugins.hook(
                "on_presence",
                &[
                    id.clone().into(),
                    old.into(),
                    p.status.clone().into(),
                    p.activity.clone().unwrap_or_default().into(),
                    name.into(),
                ],
            );
        }
    }

    /// ボイスの出入り・ミュートの変化をプラグインへ
    /// on_voice(user_id, 前のチャンネル, 今のチャンネル, サーバー, ミュート, スピーカーミュート, 名前)
    pub fn plugin_voice_change(&mut self, v: &crate::model::VoiceState) {
        let old = self.voice_states.get(&v.user_id);
        let before = old.and_then(|o| o.channel_id.clone()).unwrap_or_default();
        let unchanged = old.is_some_and(|o| {
            o.channel_id == v.channel_id && o.self_mute == v.self_mute && o.self_deaf == v.self_deaf
        });
        if unchanged {
            return;
        }
        let name = v
            .user
            .as_ref()
            .map(|u| u.display().to_owned())
            .or_else(|| old.and_then(|o| o.user.as_ref().map(|u| u.display().to_owned())))
            .or_else(|| self.user_name(&v.user_id))
            .unwrap_or_default();
        self.plugins.hook(
            "on_voice",
            &[
                v.user_id.clone().into(),
                before.into(),
                v.channel_id.clone().unwrap_or_default().into(),
                v.guild_id.clone().unwrap_or_default().into(),
                v.self_mute.into(),
                v.self_deaf.into(),
                name.into(),
            ],
        );
    }
}

impl App {
    /// FreeEmojis: 自分では使えないサーバーの絵文字・アニメ絵文字を画像の URL に置き換える
    pub fn free_emoji_links(&self, content: &str) -> String {
        if !self.plugins.on("free-emojis") || self.has_nitro() || !content.contains("<") {
            return content.to_string();
        }
        let size = self
            .plugins
            .opt_f64("free-emojis", "size")
            .unwrap_or(48.0)
            .clamp(16.0, 128.0) as u32;
        let current: Vec<&str> = self
            .sel_guild
            .as_deref()
            .and_then(|g| self.guild_emojis.get(g))
            .into_iter()
            .flatten()
            .filter(|e| e.available && !e.animated)
            .map(|e| e.id.as_str())
            .collect();
        let mut out = String::new();
        let mut rest = content;
        while let Some(start) = rest.find('<') {
            out.push_str(&rest[..start]);
            let tail = &rest[start..];
            let parsed = tail.find('>').and_then(|end| {
                let inner = &tail[1..end];
                let (animated, inner) = match inner.strip_prefix("a:") {
                    Some(r) => (true, r),
                    None => (false, inner.strip_prefix(':')?),
                };
                let (name, id) = inner.split_once(':')?;
                (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                    .then_some((end, animated, name, id))
            });
            match parsed {
                Some((end, animated, name, id)) if animated || !current.contains(&id) => {
                    let ext = if animated { "gif" } else { "webp" };
                    out.push_str(&format!(
                        "{}&quality=lossless&name={name}",
                        crate::app::emoji_cdn_url(self.cdn(), id, ext, Some(size))
                    ));
                    rest = &tail[end + 1..];
                }
                Some((end, ..)) => {
                    out.push_str(&tail[..=end]);
                    rest = &tail[end + 1..];
                }
                None => {
                    out.push('<');
                    rest = &tail[1..];
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// FileNameRandomization: アップロードの名前を変える（拡張子は残す）
    pub fn randomize_upload_names(&self, uploads: &mut [crate::clip::Upload]) {
        if !self.plugins.on("file-name-randomization") {
            return;
        }
        use rand::Rng;
        let mode = self.plugins.opt_str("file-name-randomization", "mode");
        let len = self
            .plugins
            .opt_f64("file-name-randomization", "length")
            .unwrap_or(12.0)
            .clamp(4.0, 64.0) as usize;
        let mut rng = rand::thread_rng();
        for (i, u) in uploads.iter_mut().enumerate() {
            let (stem, ext) = match u.name.rsplit_once('.') {
                Some((s, e)) if !s.is_empty() && e.len() <= 10 => (s.to_string(), format!(".{e}")),
                _ => (u.name.clone(), String::new()),
            };
            let random: String = (0..len)
                .map(|_| rng.sample(rand::distributions::Alphanumeric) as char)
                .collect();
            let name = match mode.as_str() {
                "timestamp" => format!(
                    "{}{}",
                    chrono::Utc::now().timestamp_millis() + i as i64,
                    ext
                ),
                "suffix" => format!("{stem}_{}{ext}", &random[..random.len().min(6)]),
                _ => format!("{random}{ext}"),
            };
            // SPOILER_ は残す
            u.name = if u.name.starts_with("SPOILER_") {
                format!("SPOILER_{name}")
            } else {
                name
            };
        }
    }

    /// 新着メッセージで本体が行うプラグインの処理（AutoTranslate など）
    pub fn on_plugin_message(&mut self, m: &Message) {
        let mine = self.me.as_ref().is_some_and(|u| u.id == m.author.id);
        if !mine
            && !m.content.trim().is_empty()
            && self.plugins.on("auto-translate")
            && self.plugins.translator_enabled()
        {
            let ok = self
                .plugins
                .query(
                    "auto-translate",
                    "should_translate",
                    &[m.channel_id.clone().into(), m.author.id.clone().into()],
                )
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if ok {
                let language = self.plugins.translation_target();
                let target = crate::translator::Target::Message {
                    channel: m.channel_id.clone(),
                    id: m.id.clone(),
                    original: m.content.clone(),
                    generation: self.plugins.generation,
                    manual: false,
                };
                let _ = self.translator.request(
                    target,
                    m.content.clone(),
                    language,
                    self.waker.clone(),
                );
            }
        }
    }

    /// 同梱プラグインの状態を、毎回の poll で反映する
    pub fn sync_plugin_flags(&mut self) {
        self.startup_page();
        ICON_ANIMATE.store(
            self.plugins.on("auto-animate"),
            std::sync::atomic::Ordering::Relaxed,
        );
        ICON_HIRES.store(
            self.plugins.on("high-res-profile-images"),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

impl App {
    /// 返信を始める（返信ボタンと同じ）
    pub fn start_reply(&mut self, m: Message) {
        if self.editing.take().is_some() {
            self.input.clear();
        }
        self.reply_to = Some(m);
        self.focus_input = true;
    }

    /// 自分のメッセージの編集を始める（編集ボタンと同じ）
    pub fn start_edit(&mut self, m: Message) {
        self.input = crate::emoji::shorten(&m.content).0;
        self.editing = Some(m);
        self.reply_to = None;
        self.focus_input = true;
    }

    /// メッセージの行が押された（DoubleClickToReply・BetterDoubleClickToEdit・MessageUtilities）。
    /// 何かしたら true
    pub fn message_click(
        &mut self,
        m: Message,
        count: usize,
        shift: bool,
        ctrl: bool,
        alt: bool,
    ) -> bool {
        let deleted = m.log.as_ref().is_some_and(|l| l.deleted_at.is_some());
        if deleted {
            return false;
        }
        let mine = self.me.as_ref().is_some_and(|u| u.id == m.author.id);
        let p = &self.plugins;
        if p.on("message-utilities") && count == 1 {
            if alt && shift {
                if self.can_pin(
                    m.guild_id.as_deref().or(self.sel_guild.as_deref()),
                    &m.channel_id,
                ) {
                    let pinned = m.pinned;
                    self.set_pinned(&m, !pinned);
                    return true;
                }
            } else if ctrl && alt {
                self.clipboard_out = Some(m.content.clone());
                self.show_toast(tr!("テキストをコピーしました", "Text copied", "已复制文字"));
                return true;
            } else if ctrl && shift && mine {
                self.send(Cmd::Delete {
                    channel_id: m.channel_id.clone(),
                    id: m.id.clone(),
                });
                return true;
            } else if ctrl && mine {
                self.start_edit(m);
                return true;
            } else if alt {
                self.start_reply(m);
                return true;
            }
        }
        if count != 2 {
            return false;
        }
        if shift || ctrl || alt {
            return false;
        }
        if mine && p.on("better-double-click-to-edit") {
            self.start_edit(m);
            return true;
        }
        if !mine && p.on("double-click-to-reply") {
            self.start_reply(m);
            return true;
        }
        false
    }

    /// MoreQuickReacts: ツールバーに並べる絵文字
    pub fn quick_reacts(&self) -> Vec<String> {
        if !self.plugins.on("more-quick-reacts") {
            return Vec::new();
        }
        let list = self.plugins.opt_str("more-quick-reacts", "emojis");
        list.split([',', ' '])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(10)
            .map(str::to_owned)
            .collect()
    }

    /// JumpToTop: チャンネルの最初のメッセージへ飛ぶ
    pub fn jump_to_top(&mut self) {
        let Some(channel) = self.sel_channel.clone() else {
            return;
        };
        let id = self.api(net::ApiCall::GetMessages {
            channel_id: channel.clone(),
            before: None,
            after: Some("0".into()),
            around: None,
            limit: 1,
        });
        self.jump_top_request = Some((id, channel));
        self.show_toast(tr!(
            "最初のメッセージを探しています…",
            "Finding the first message…",
            "正在查找第一条消息…"
        ));
    }

    /// 同梱プラグインが出した REST の結果なら扱って true
    pub fn bd_api_result(&mut self, id: u64, result: &Result<serde_json::Value, String>) -> bool {
        if self.friend_code_result(id, result) {
            return true;
        }
        if self
            .jump_top_request
            .as_ref()
            .is_some_and(|(r, _)| *r == id)
        {
            let (_, channel) = self.jump_top_request.take().unwrap();
            let first = result
                .as_ref()
                .ok()
                .and_then(|v| v.as_array())
                .and_then(|a| {
                    a.iter()
                        .filter_map(|m| m["id"].as_str())
                        .min_by_key(|s| s.parse::<u64>().unwrap_or(u64::MAX))
                })
                .map(str::to_owned);
            match first {
                Some(mid) => {
                    let guild = self.guild_of_channel(&channel);
                    self.jump_to_message(guild, channel, mid);
                }
                None => self.show_toast(tr!(
                    "最初のメッセージを読めませんでした",
                    "Couldn't load the first message",
                    "无法加载第一条消息"
                )),
            }
            return true;
        }
        if let Some(key) = self.peek_requests.remove(&id) {
            let found = result
                .as_ref()
                .ok()
                .and_then(|v| v.as_array())
                .and_then(|a| a.iter().find(|m| m["id"].as_str() == Some(key.1.as_str())))
                .and_then(|m| serde_json::from_value::<Message>(m.clone()).ok());
            // 控えは際限なく増やさない（いっぱいなら捨てて取り直す）
            if self.peeks.len() >= 500 {
                self.peeks.clear();
            }
            self.peeks.insert(key, found.map(Box::new));
            self.bump_msgs();
            return true;
        }
        false
    }

    /// PeekMessageLinks: 本文のメッセージリンクの先（読み込んでいなければ読みに行く）
    pub fn peek_links(&mut self, m: &Message) -> Vec<(String, String, Option<Message>)> {
        if !self.plugins.on("peek-message-links") || !m.content.contains("/channels/") {
            return Vec::new();
        }
        let mut out = Vec::new();
        for part in m.content.split_whitespace() {
            let part = part.trim_matches(|c| c == '<' || c == '>');
            let Some(rest) = part
                .strip_prefix("https://discord.com/channels/")
                .or_else(|| part.strip_prefix("https://ptb.discord.com/channels/"))
                .or_else(|| part.strip_prefix("https://canary.discord.com/channels/"))
                .or_else(|| part.strip_prefix("https://discordapp.com/channels/"))
            else {
                continue;
            };
            let ids: Vec<&str> = rest.split('/').collect();
            if ids.len() < 3 {
                continue;
            }
            let (cid, mid) = (
                ids[1].to_string(),
                ids[2]
                    .trim_end_matches(|c: char| !c.is_ascii_digit())
                    .to_string(),
            );
            // 他人の本文から取った ID は API のパスに入るので、数字だけのものに限る
            if !crate::model::is_snowflake(&cid) || !crate::model::is_snowflake(&mid) {
                continue;
            }
            let key = (cid.clone(), mid.clone());
            if let Some(found) = self.find_message(&cid, &mid) {
                out.push((cid, mid, Some(found)));
            } else if let Some(p) = self.peeks.get(&key) {
                out.push((cid, mid, p.as_deref().cloned()));
            } else if !self.peek_requests.values().any(|k| *k == key)
                && self.peek_requests.len() < MAX_PEEK_REQUESTS
            {
                let id = self.api(net::ApiCall::GetMessages {
                    channel_id: cid.clone(),
                    before: None,
                    after: None,
                    around: Some(mid.clone()),
                    limit: 1,
                });
                self.peek_requests.insert(id, key);
            }
            if out.len() >= 3 {
                break;
            }
        }
        out
    }

    /// UnsuppressEmbeds: 埋め込みを出さないようにしたメッセージの埋め込みを戻す
    pub fn unsuppress_embeds(&mut self, m: &Message) {
        self.api(net::ApiCall::Raw {
            method: reqwest::Method::PATCH,
            path: format!("/channels/{}/messages/{}", m.channel_id, m.id),
            body: Some(serde_json::json!({ "flags": m.flags & !4 })),
        });
    }
}

impl App {
    /// Toggle Your Stuff: 「ctrl+alt+1=plugin-id」のキーでプラグインをオン・オフする。何かしたら true
    pub fn toggle_hotkey(&mut self, k: &gpui::Keystroke) -> bool {
        if !self.plugins.on("toggle-your-stuff") {
            return false;
        }
        let m = &k.modifiers;
        if !(m.control || m.alt || m.platform) {
            return false;
        }
        let mut name = String::new();
        if m.control {
            name.push_str("ctrl+");
        }
        if m.alt {
            name.push_str("alt+");
        }
        if m.shift {
            name.push_str("shift+");
        }
        if m.platform {
            name.push_str("super+");
        }
        name.push_str(&k.key.to_lowercase());
        let binds = self.plugins.opt_str("toggle-your-stuff", "binds");
        let targets: Vec<String> = crate::app::bd_display::parse_map(&binds)
            .into_iter()
            .filter(|(key, _)| key.to_lowercase().replace(' ', "") == name)
            .flat_map(|(_, ids)| {
                ids.split(',')
                    .map(|s| s.trim().to_string())
                    .collect::<Vec<_>>()
            })
            .filter(|id| !id.is_empty() && id != "toggle-your-stuff")
            .collect();
        if targets.is_empty() {
            return false;
        }
        for id in &targets {
            self.plugins.toggle(id, &mut self.settings.enabled_plugins);
            let on = self.plugins.on(id);
            let name = self
                .plugins
                .entries
                .iter()
                .find(|p| &p.manifest.id == id)
                .map(|p| p.manifest.name.clone())
                .unwrap_or_else(|| id.clone());
            self.show_toast(&if on {
                tr!(
                    "{name} をオンにしました",
                    "Turned on {name}",
                    "已开启 {name}",
                )
            } else {
                tr!(
                    "{name} をオフにしました",
                    "Turned off {name}",
                    "已关闭 {name}",
                )
            });
        }
        self.save_settings();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_names_drop_old_and_sent() {
        let mut app = App::default();
        let now = std::time::Instant::now();
        let old = now - std::time::Duration::from_secs(11);
        app.typing.insert(
            "c".into(),
            vec![
                ("1".into(), "Old".into(), old),
                ("2".into(), "Alice".into(), now),
                ("3".into(), "Bob".into(), now),
            ],
        );
        assert_eq!(app.typing_names("c"), ["Alice", "Bob"]);
        app.typing_stopped("c", "2");
        assert_eq!(app.typing_names("c"), ["Bob"]);
        assert!(app.typing_names("other").is_empty());
    }

    #[test]
    fn typing_start_skips_me() {
        let mut app = App::default();
        app.me =
            Some(serde_json::from_value(serde_json::json!({"id": "9", "username": "me"})).unwrap());
        app.on_typing_start(&serde_json::json!({"channel_id": "c", "user_id": "9"}));
        app.on_typing_start(&serde_json::json!({
            "channel_id": "c", "user_id": "7",
            "member": {"nick": "Nick", "user": {"id": "7", "username": "seven"}}
        }));
        assert_eq!(app.typing_names("c"), ["Nick"]);
    }

    #[test]
    fn split_respects_limit_and_lines() {
        let text = (0..300)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let parts = split_message(&text, 2000);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| message_text_len(p) <= 2000));
        assert_eq!(parts.join("\n"), text);
    }

    #[test]
    fn split_reopens_code_blocks() {
        let text = format!("```rust\n{}\n```", "let x = 1;\n".repeat(400));
        let parts = split_message(&text, 2000);
        assert!(parts.len() > 1);
        for p in &parts {
            assert!(message_text_len(p) <= 2000);
            assert_eq!(p.matches("```").count() % 2, 0, "{p}");
        }
        assert!(parts[1].starts_with("```rust"));
    }

    #[test]
    fn split_long_fence_line_terminates() {
        // ``` で始まる 2000 文字を超える 1 行（空白入り）でも止まる
        let text = format!("```{}```", "word ".repeat(600));
        let parts = split_message(&text, 2000);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| message_text_len(p) <= 2000));
        // 開き直しは ``` だけ（行の中身を丸ごと持ち越さない）
        assert!(parts[1].starts_with("```\n"));

        // 閉じない ``` で始まる長い行・小さい limit でも止まる
        let text = format!("```{}", "word ".repeat(600));
        let parts = split_message(&text, 16);
        assert!(parts.iter().all(|p| message_text_len(p) <= 16), "{parts:?}");
        let text = format!("```abcdefghijklmnopqrst\n{}", "x".repeat(100));
        let parts = split_message(&text, 16);
        assert!(parts.iter().all(|p| message_text_len(p) <= 16), "{parts:?}");
    }

    #[test]
    fn fence_detection() {
        assert_eq!(open_fence("```rust\nlet x;"), Some("```rust".into()));
        assert_eq!(open_fence("```a b c\nx"), Some("```".into()));
        assert_eq!(open_fence("```inline```\nx"), None);
        assert_eq!(open_fence("```\nx\n```"), None);
    }
}
