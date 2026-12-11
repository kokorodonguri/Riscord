//! チャンネル・カテゴリの作成と、サーバーのチャンネル一覧をゲートウェイの知らせで更新する処理。
use super::*;

const ADMINISTRATOR: u64 = 1 << 3;
const MANAGE_CHANNELS: u64 = 1 << 4;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChannelDraft {
    pub guild_id: String,
    /// 0 = テキスト、2 = ボイス、4 = カテゴリ、15 = フォーラム
    pub kind: u8,
    pub name: String,
    pub parent_id: Option<String>,
    pub pending: Option<u64>,
    pub error: Option<String>,
}

/// 作る本体を作る。テキスト系の名前は公式クライアントと同じく小文字にし、空白を - にする
pub fn channel_body(d: &ChannelDraft) -> Result<serde_json::Value, &'static str> {
    if !matches!(d.kind, 0 | 2 | 4 | 15) {
        return Err(tr!(
            "作れない種類です",
            "This type can't be created",
            "无法创建此类型"
        ));
    }
    let mut name = d.name.trim().to_owned();
    if matches!(d.kind, 0 | 15) {
        name = name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("-")
            .to_lowercase();
    }
    if name.is_empty() || name.chars().count() > 100 {
        return Err(tr!(
            "名前は 1〜100 文字にしてください",
            "Names must be 1–100 characters",
            "名称须为 1–100 个字符"
        ));
    }
    let mut body = serde_json::json!({ "name": name, "type": d.kind });
    if d.kind != 4 {
        if let Some(p) = &d.parent_id {
            body["parent_id"] = p.clone().into();
        }
    }
    Ok(body)
}

impl App {
    /// チャンネルを作る項目を出すか（分からないときは出しておき、Discord の判定に任せる）
    pub fn can_create_channels(&self, guild_id: &str) -> bool {
        self.guild_perms(guild_id)
            .is_none_or(|p| p & (MANAGE_CHANNELS | ADMINISTRATOR) != 0)
    }

    /// 作成の画面を開く。category = カテゴリを作る
    pub fn open_channel_create(&mut self, guild_id: &str, category: bool) {
        if !self.guilds.iter().any(|g| g.id == guild_id) || !self.can_create_channels(guild_id) {
            return;
        }
        self.channel_draft = Some(ChannelDraft {
            guild_id: guild_id.to_owned(),
            kind: if category { 4 } else { 0 },
            ..Default::default()
        });
    }

    /// サーバーのカテゴリ（作るチャンネルを入れる先の候補）
    pub fn guild_categories(&self, guild_id: &str) -> Vec<(String, String)> {
        let mut cats: Vec<&Channel> = self
            .channels
            .get(guild_id)
            .into_iter()
            .flatten()
            .filter(|c| c.kind == Channel::CATEGORY)
            .collect();
        cats.sort_by_key(|c| c.position);
        cats.into_iter()
            .map(|c| (c.id.clone(), c.name.clone().unwrap_or_default()))
            .collect()
    }

    pub fn submit_channel_create(&mut self) {
        let Some(d) = self.channel_draft.clone() else {
            return;
        };
        if d.pending.is_some() {
            return;
        }
        let body = match channel_body(&d) {
            Ok(b) => b,
            Err(e) => {
                self.channel_draft.as_mut().unwrap().error = Some(e.into());
                return;
            }
        };
        if !self.can_create_channels(&d.guild_id) {
            self.channel_draft.as_mut().unwrap().error = Some(
                tr!(
                    "チャンネルを管理する権限がありません",
                    "You don't have permission to manage channels",
                    "你没有管理频道的权限"
                )
                .into(),
            );
            return;
        }
        let id = self.role_queue(net::ApiCall::CreateChannel {
            guild_id: d.guild_id,
            body,
        });
        let draft = self.channel_draft.as_mut().unwrap();
        draft.error = None;
        match id {
            Some(id) => draft.pending = Some(id),
            None => {
                draft.error = Some(
                    tr!(
                        "送信できませんでした。再接続してください",
                        "Couldn't send. Please reconnect",
                        "无法发送。请重新连接"
                    )
                    .into(),
                )
            }
        }
    }

    pub fn is_channel_create_request(&self, id: u64) -> bool {
        self.channel_draft
            .as_ref()
            .is_some_and(|d| d.pending == Some(id))
    }

    pub fn channel_create_result(&mut self, result: Result<serde_json::Value, String>) {
        let Some(d) = self.channel_draft.as_mut() else {
            return;
        };
        d.pending = None;
        match result {
            Ok(v) => {
                let gid = d.guild_id.clone();
                self.channel_draft = None;
                let created = serde_json::from_value::<Channel>(v).ok();
                if let Some(c) = created {
                    let (id, text) = (c.id.clone(), c.is_text());
                    self.upsert_guild_channel(&gid, c);
                    // 作ったテキストチャンネルを開く（公式クライアントと同じ）
                    if text && self.sel_guild.as_deref() == Some(gid.as_str()) {
                        self.open_channel(id);
                    }
                }
                self.show_toast(tr!("作成しました", "Created", "已创建"));
            }
            Err(e) => {
                d.error = Some(super::pins::api_error_text(
                    &e,
                    tr!("作成できませんでした", "Couldn't create", "无法创建"),
                ))
            }
        }
    }

    /// サーバーのチャンネルを足す・置き換える（一覧の並び: テキスト→ボイス、position 順）
    pub(super) fn upsert_guild_channel(&mut self, guild_id: &str, c: Channel) {
        self.names_ver = self.names_ver.wrapping_add(1);
        let Some(list) = self.channels.get_mut(guild_id) else {
            // 一覧をまだ読んでいなければ、開いたときに読む
            return;
        };
        match list.iter_mut().find(|x| x.id == c.id) {
            Some(slot) => {
                // 更新の通知の最新メッセージ ID は古いことがあるので、新しい方を残す（DM と同じ扱い）
                let last = slot.last_message_id.take();
                *slot = c;
                if let Some(last) = last {
                    if slot
                        .last_message_id
                        .as_deref()
                        .is_none_or(|n| crate::message_log::snowflake_cmp(n, &last).is_lt())
                    {
                        slot.last_message_id = Some(last);
                    }
                }
            }
            None => list.push(c),
        }
        list.sort_by_key(|c| (c.is_voice(), c.position));
    }

    /// DM（グループ DM を含む）の CHANNEL_CREATE / CHANNEL_UPDATE / CHANNEL_DELETE
    pub(super) fn on_dm_channel_event(&mut self, t: &str, d: &serde_json::Value) {
        if t == "CHANNEL_DELETE" {
            // DM を閉じた・グループから抜けた
            let Some(id) = d["id"].as_str() else { return };
            self.dms.retain(|c| c.id != id);
            if !self.dms_fetched {
                self.dms_deleted_while_loading.insert(id.to_owned());
                self.dms_added_while_loading.remove(id);
            }
            self.read_state.unread.remove(id);
            self.read_state.mention_counts.remove(id);
            // 閉じた DM を開いていたら選択を外す
            if self.sel_guild.is_none() && self.sel_channel.as_deref() == Some(id) {
                self.leave_channel();
                self.sel_channel = None;
            }
            return;
        }
        let Ok(c) = serde_json::from_value::<Channel>(d.clone()) else {
            return;
        };
        // 1 = DM、3 = グループ DM。それ以外（スレッドなど）はここでは扱わない
        if !matches!(c.kind, 1 | 3) {
            return;
        }
        match self.dms.iter_mut().find(|x| x.id == c.id) {
            Some(slot) => {
                // 更新の通知には最後のメッセージが入っていないことがあるので、知っている値を残す
                let last = slot.last_message_id.take();
                *slot = c;
                if slot.last_message_id.is_none() {
                    slot.last_message_id = last;
                }
            }
            None => {
                let at = self
                    .dms
                    .iter()
                    .position(|x| x.last_id() < c.last_id())
                    .unwrap_or(self.dms.len());
                self.note_dm_added(&c.id);
                self.dms.insert(at, c);
            }
        }
    }

    /// DM 一覧の取得中に DM が増えたら覚えておく（届いた一覧で消さないため）
    pub(super) fn note_dm_added(&mut self, id: &str) {
        if !self.dms_fetched {
            self.dms_deleted_while_loading.remove(id);
            self.dms_added_while_loading.insert(id.to_owned());
        }
    }

    /// 一覧にない DM に新着が来たとき（閉じていた DM など）、送り主との DM として先頭に足す。
    /// グループかどうかはメッセージから分からないので仮の行にし、チャンネルを取り直して置き換える
    pub(super) fn ensure_dm_listed(&mut self, m: &crate::model::Message) {
        if m.guild_id.is_some() || self.dms.iter().any(|c| c.id == m.channel_id) {
            return;
        }
        let placeholder = serde_json::json!({
            "id": m.channel_id,
            "type": 1,
            "recipients": [m.author],
            "last_message_id": m.id,
        });
        if let Ok(c) = serde_json::from_value::<Channel>(placeholder) {
            self.note_dm_added(&c.id);
            self.dms.insert(0, c);
            // 種類（グループ DM か）・名前・参加者を正しくするため取り直す
            let id = self.api(net::ApiCall::GetChannel(m.channel_id.clone()));
            self.dm_lookups.insert(id);
        }
    }

    /// CHANNEL_CREATE / CHANNEL_UPDATE / CHANNEL_DELETE
    pub(super) fn on_guild_channel_event(&mut self, t: &str, d: &serde_json::Value) {
        let Some(gid) = d["guild_id"].as_str().map(str::to_owned) else {
            self.on_dm_channel_event(t, d);
            return;
        };
        // 一覧を読み込み中なら、届いたあとに当て直すため覚えておく
        if let Some(pending) = self.channel_events_while_loading.get_mut(&gid) {
            if pending.len() < 500 {
                pending.push((t.to_owned(), d.clone()));
            }
        }
        // チャンネル名が変わるかもしれない
        self.names_ver = self.names_ver.wrapping_add(1);
        if t == "CHANNEL_DELETE" {
            let Some(id) = d["id"].as_str() else { return };
            if let Some(list) = self.channels.get_mut(&gid) {
                list.retain(|c| c.id != id);
            }
            self.read_state.unread.remove(id);
            self.read_state.mention_counts.remove(id);
            self.read_state.hidden_read_marks.remove(id);
            if self.sel_channel.as_deref() == Some(id) && self.sel_guild.as_deref() == Some(&gid) {
                self.leave_channel();
                self.sel_channel = None;
            }
            return;
        }
        if let Ok(c) = serde_json::from_value::<Channel>(d.clone()) {
            if let (Some(base), Some(roles), Some(me)) = (
                self.guild_perms(&gid),
                self.my_roles.get(&gid),
                self.me.as_ref(),
            ) {
                // カテゴリ自身が見えなくても、見える子チャンネルがあれば見出しとして残す（一覧の読み込みと同じ扱い）
                let category_with_children = c.kind == Channel::CATEGORY
                    && self.channels.get(&gid).is_some_and(|list| {
                        list.iter()
                            .any(|x| x.parent_id.as_deref() == Some(c.id.as_str()))
                    });
                if !category_with_children && !crate::model::can_view(&c, &gid, base, roles, &me.id)
                {
                    if let Some(list) = self.channels.get_mut(&gid) {
                        list.retain(|old| old.id != c.id);
                    }
                    // 見られなくなったチャンネルの未読・メンションは消せなくなるので一緒に消す
                    self.read_state.unread.remove(&c.id);
                    self.read_state.mention_counts.remove(&c.id);
                    self.read_state.hidden_read_marks.remove(&c.id);
                    if self.sel_guild.as_deref() == Some(&gid)
                        && self.sel_channel.as_deref() == Some(&c.id)
                    {
                        self.leave_channel();
                        self.sel_channel = None;
                    }
                    return;
                }
            }
            self.upsert_guild_channel(&gid, c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(perms: u64) -> (App, tokio::sync::mpsc::UnboundedReceiver<Cmd>) {
        let mut app = App {
            guilds: vec![serde_json::from_value(serde_json::json!({
                "id": "1", "name": "g", "permissions": perms.to_string()
            }))
            .unwrap()],
            ..Default::default()
        };
        app.channels.insert("1".into(), Vec::new());
        let (_, ev) = std::sync::mpsc::channel();
        let (cmd, rx) = tokio::sync::mpsc::unbounded_channel();
        app.backend = Some(Backend { cmd, ev });
        (app, rx)
    }

    #[test]
    fn body_normalizes_text_names_and_drops_parent_for_categories() {
        let d = |kind, name: &str| ChannelDraft {
            kind,
            name: name.into(),
            parent_id: Some("9".into()),
            ..Default::default()
        };
        let b = channel_body(&d(0, "  Hello  World ")).unwrap();
        assert_eq!(b["name"], "hello-world");
        assert_eq!(b["parent_id"], "9");
        assert_eq!(
            channel_body(&d(2, " ボイス 1 ")).unwrap()["name"],
            "ボイス 1"
        );
        let cat = channel_body(&d(4, "Cat")).unwrap();
        assert!(cat.get("parent_id").is_none());
        assert!(channel_body(&d(0, "   ")).is_err());
        assert!(channel_body(&d(0, &"a".repeat(101))).is_err());
        assert!(channel_body(&d(13, "stage")).is_err());
    }

    #[test]
    fn create_sends_once_and_adds_the_channel() {
        let (mut app, mut rx) = app(MANAGE_CHANNELS);
        app.sel_guild = Some("1".into());
        app.open_channel_create("1", false);
        app.channel_draft.as_mut().unwrap().name = "general".into();
        app.submit_channel_create();
        app.submit_channel_create();
        let Cmd::Api { id, call } = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(rx.try_recv().is_err(), "送信中は二重に送らない");
        assert!(matches!(call, net::ApiCall::CreateChannel { .. }));
        assert!(app.is_channel_create_request(id));
        app.channel_create_result(Ok(serde_json::json!({
            "id": "50", "type": 0, "name": "general", "guild_id": "1"
        })));
        assert!(app.channel_draft.is_none());
        assert_eq!(app.channels["1"][0].id, "50");
        assert_eq!(app.sel_channel.as_deref(), Some("50"));
    }

    #[test]
    fn failure_keeps_the_draft_and_no_permission_sends_nothing() {
        let (mut app, mut rx) = app(MANAGE_CHANNELS);
        app.open_channel_create("1", true);
        app.channel_draft.as_mut().unwrap().name = "cat".into();
        app.submit_channel_create();
        rx.try_recv().unwrap();
        app.channel_create_result(Err("POST /guilds/1/channels: 403 Forbidden {}".into()));
        let d = app.channel_draft.as_ref().unwrap();
        assert!(d.error.as_deref().unwrap().contains("権限"));
        assert_eq!(d.name, "cat");
        let (mut none, mut rx) = self::app(0);
        none.open_channel_create("1", false);
        assert!(none.channel_draft.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn gateway_events_update_the_channel_list() {
        let (mut app, _) = app(0);
        app.sel_guild = Some("1".into());
        let ch = |id: &str, kind: u8, pos: i32| serde_json::json!({"id": id, "type": kind, "name": id, "position": pos, "guild_id": "1"});
        app.on_guild_channel_event("CHANNEL_CREATE", &ch("v", 2, 0));
        app.on_guild_channel_event("CHANNEL_CREATE", &ch("b", 0, 1));
        app.on_guild_channel_event("CHANNEL_CREATE", &ch("a", 0, 0));
        let ids: Vec<&str> = app.channels["1"].iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "v"]);
        app.on_guild_channel_event("CHANNEL_UPDATE", &ch("b", 0, -1));
        assert_eq!(app.channels["1"][0].id, "b");
        app.sel_channel = Some("a".into());
        app.on_guild_channel_event("CHANNEL_DELETE", &ch("a", 0, 0));
        assert_eq!(app.channels["1"].len(), 2);
        assert!(app.sel_channel.is_none());
        // DM の知らせ（guild_id なし）では何もしない
        app.on_guild_channel_event(
            "CHANNEL_CREATE",
            &serde_json::json!({"id": "dm", "type": 1}),
        );
        assert_eq!(app.channels["1"].len(), 2);
    }

    #[test]
    fn gateway_does_not_add_hidden_channels_and_removes_revoked_ones() {
        let (mut app, _) = app(crate::model::VIEW_CHANNEL);
        app.me =
            Some(serde_json::from_value(serde_json::json!({"id":"me", "username":"me"})).unwrap());
        app.my_roles.insert("1".into(), vec![]);
        let visible = serde_json::json!({"id":"a", "type":0, "name":"a", "guild_id":"1"});
        let hidden = serde_json::json!({"id":"a", "type":0, "name":"a", "guild_id":"1",
            "permission_overwrites":[{"id":"1", "type":0, "deny": "1024", "allow":"0"}]});
        app.on_guild_channel_event("CHANNEL_CREATE", &hidden);
        assert!(app.channels["1"].is_empty());
        app.on_guild_channel_event("CHANNEL_CREATE", &visible);
        assert_eq!(app.channels["1"].len(), 1);
        app.sel_guild = Some("1".into());
        app.sel_channel = Some("a".into());
        app.on_guild_channel_event("CHANNEL_UPDATE", &hidden);
        assert!(app.channels["1"].is_empty());
        assert!(app.sel_channel.is_none());
    }

    #[test]
    fn guild_permissions_use_current_roles_instead_of_startup_snapshot() {
        let (mut app, _) = app(crate::model::VIEW_CHANNEL);
        let role = |permissions: u64| {
            serde_json::from_value(serde_json::json!({
                "id":"1", "name":"everyone", "permissions":permissions.to_string()
            }))
            .unwrap()
        };
        app.my_roles.insert("1".into(), vec![]);
        app.roles.insert("1".into(), vec![role(0)]);
        assert_eq!(app.guild_perms("1"), Some(0));
        app.roles
            .insert("1".into(), vec![role(crate::model::VIEW_CHANNEL)]);
        assert_eq!(app.guild_perms("1"), Some(crate::model::VIEW_CHANNEL));
    }

    #[test]
    fn dm_channel_events_keep_the_dm_list_current() {
        let (mut app, mut rx) = app(0);
        let dm = |id: &str, last: &str| {
            serde_json::json!({"id": id, "type": 1, "last_message_id": last,
                "recipients": [{"id": "u1", "username": "a"}]})
        };
        app.on_guild_channel_event("CHANNEL_CREATE", &dm("10", "100"));
        app.on_guild_channel_event("CHANNEL_CREATE", &dm("11", "200"));
        let ids: Vec<_> = app.dms.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["11", "10"], "新しい順");
        // 更新に last_message_id が無くても、知っている値を残す
        app.on_guild_channel_event(
            "CHANNEL_UPDATE",
            &serde_json::json!({"id": "10", "type": 1, "recipients": []}),
        );
        assert_eq!(app.dms[1].last_message_id.as_deref(), Some("100"));
        app.read_state.mention_counts.insert("11".into(), (None, 2));
        app.on_guild_channel_event(
            "CHANNEL_DELETE",
            &serde_json::json!({"id": "11", "type": 1}),
        );
        assert_eq!(app.dms.len(), 1);
        assert!(app.read_state.mention_counts.is_empty());
        // 一覧にない DM の新着は、送り主との DM として足す
        let m: crate::model::Message = serde_json::from_value(serde_json::json!({
            "id": "300", "channel_id": "12", "content": "hi",
            "author": {"id": "u2", "username": "b"}, "timestamp": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        app.ensure_dm_listed(&m);
        assert_eq!(app.dms[0].id, "12");
        assert_eq!(app.dms[0].recipients[0].id, "u2");
        // 取り直したチャンネルがグループ DM なら、仮の行を置き換える
        let Some(Cmd::Api { id, call }) = std::iter::from_fn(|| rx.try_recv().ok()).last() else {
            panic!("取り直していない")
        };
        assert!(matches!(call, net::ApiCall::GetChannel(ref c) if c == "12"));
        app.on_api_result(
            id,
            call,
            Ok(serde_json::json!({"id": "12", "type": 3, "name": "仲間",
                "recipients": [{"id": "u2", "username": "b"}, {"id": "u3", "username": "c"}]})),
        );
        assert_eq!(app.dms[0].kind, 3);
        assert_eq!(app.dms[0].name.as_deref(), Some("仲間"));
        assert_eq!(
            app.dms[0].last_message_id.as_deref(),
            Some("300"),
            "知っている最新は残す"
        );
    }

    #[test]
    fn hidden_channel_drops_its_badges() {
        let (mut app, _) = app(0);
        app.my_roles.insert("1".into(), vec![]);
        app.me = Some(
            serde_json::from_value(serde_json::json!({"id": "me", "username": "me"})).unwrap(),
        );
        app.read_state
            .mention_counts
            .insert("5".into(), (Some("1".into()), 3));
        app.read_state.unread.insert("5".into(), Some("1".into()));
        app.on_guild_channel_event(
            "CHANNEL_UPDATE",
            &serde_json::json!({"id": "5", "guild_id": "1", "type": 0, "name": "x"}),
        );
        assert!(app.read_state.mention_counts.is_empty());
        assert!(app.read_state.unread.is_empty());
    }
}
