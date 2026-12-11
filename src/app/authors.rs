//! REST で読んだメッセージには投稿者のサーバーでの情報（ニックネーム・ロール・サーバー別アバター）が付かない。
//! 手元のメンバーから補い、知らない投稿者はゲートウェイ（op 8）でまとめて問い合わせて、届いたら書き足す。
//! 描画はメッセージの member をそのまま使うので、毎フレームのメンバー探しは要らない。
use super::*;

/// op 8 で一度に問い合わせるユーザー数の上限（Discord の上限）
const MEMBER_REQUEST_CHUNK: usize = 100;

impl App {
    /// チャンネル（スレッドを含む）が属するサーバー
    pub fn guild_of_channel(&self, channel_id: &str) -> Option<String> {
        self.channels
            .iter()
            .chain(self.threads.iter())
            .find(|(_, chs)| chs.iter().any(|c| c.id == channel_id))
            .map(|(g, _)| g.clone())
    }

    /// 読んだメッセージに投稿者の member を補い、分からない投稿者を問い合わせる
    pub fn fill_message_members(&mut self, channel_id: &str, messages: &mut [Message]) {
        let Some(gid) = self.guild_of_channel(channel_id) else {
            return;
        };
        let known: HashMap<&str, &Member> = self
            .members
            .get(&gid)
            .into_iter()
            .flatten()
            .filter_map(|m| Some((m.user.as_ref()?.id.as_str(), m)))
            .collect();
        let requested = self.requested_members.entry(gid.clone()).or_default();
        let mut ask = Vec::new();
        let mut fill = |m: &mut Message| {
            if m.member.is_some() || m.author.id.is_empty() {
                return;
            }
            match known.get(m.author.id.as_str()) {
                Some(member) => m.member = Some(strip_user(member)),
                None => {
                    if requested.insert(m.author.id.clone()) {
                        ask.push(m.author.id.clone());
                    }
                }
            }
        };
        for m in messages.iter_mut() {
            fill(m);
            if let Some(r) = m.referenced_message.as_deref_mut() {
                fill(r);
            }
        }
        for chunk in ask.chunks(MEMBER_REQUEST_CHUNK) {
            self.send(Cmd::Gateway(net::request_guild_members(
                &gid,
                None,
                Some(chunk),
                0,
                false,
            )));
        }
    }

    /// 問い合わせたメンバーが届いたら、そのサーバーの読み込み済みメッセージに書き足す
    pub(super) fn apply_requested_members(&mut self, gid: &str, members: &[Member]) {
        let Some(requested) = self.requested_members.get(gid) else {
            return;
        };
        let found: HashMap<&str, &Member> = members
            .iter()
            .filter_map(|m| Some((m.user.as_ref()?.id.as_str(), m)))
            .filter(|(id, _)| requested.contains(*id))
            .collect();
        if found.is_empty() {
            return;
        }
        let channels: HashSet<&str> = self
            .channels
            .get(gid)
            .into_iter()
            .chain(self.threads.get(gid))
            .flatten()
            .map(|c| c.id.as_str())
            .collect();
        let mut changed = false;
        for (cid, list) in self.messages.iter_mut() {
            if !channels.contains(cid.as_str()) {
                continue;
            }
            for m in list.iter_mut() {
                changed |= patch(m, &found);
                if let Some(r) = m.referenced_message.as_deref_mut() {
                    changed |= patch(r, &found);
                }
            }
        }
        if changed {
            self.bump_msgs();
        }
    }
}

/// ボイスの参加者。サーバー参加時（READY / GUILD_CREATE）の voice state には member が付かないので、
/// 手元のメンバーから名前を引き、知らない人は op 8 で問い合わせる
impl App {
    fn guild_member(&self, gid: &str, user_id: &str) -> Option<&Member> {
        self.members
            .get(gid)?
            .iter()
            .find(|m| m.user.as_ref().is_some_and(|u| u.id == user_id))
    }

    /// ボイスの参加者のユーザー
    pub fn voice_user(&self, v: &VoiceState) -> Option<User> {
        v.user
            .clone()
            .or_else(|| {
                let gid = v.guild_id.as_deref()?;
                self.guild_member(gid, &v.user_id)?.user.clone()
            })
            .or_else(|| self.find_user(&v.user_id))
    }

    /// ボイスの参加者の表示名（EditUsers → ニックネーム → 表示名 → ユーザー名 → ID）
    pub fn voice_name(&self, v: &VoiceState, user: Option<&User>) -> String {
        if let Some(n) = self.bd_user_name(&v.user_id) {
            return n;
        }
        let member = v
            .guild_id
            .as_deref()
            .and_then(|g| self.guild_member(g, &v.user_id));
        v.nick
            .as_deref()
            .or_else(|| member.and_then(|m| m.nick.as_deref()))
            .or_else(|| user.map(User::display))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| v.user_id.clone())
    }

    /// 名前の分からないサーバーのボイス参加者を問い合わせる
    pub(super) fn request_voice_members(&mut self, list: &[VoiceState]) {
        let mut ask: HashMap<String, Vec<String>> = HashMap::new();
        for v in list {
            let Some(gid) = v.guild_id.as_deref() else {
                continue;
            };
            if v.channel_id.is_none()
                || v.user.is_some()
                || self.guild_member(gid, &v.user_id).is_some()
            {
                continue;
            }
            if self
                .requested_members
                .entry(gid.to_owned())
                .or_default()
                .insert(v.user_id.clone())
            {
                ask.entry(gid.to_owned())
                    .or_default()
                    .push(v.user_id.clone());
            }
        }
        for (gid, ids) in ask {
            for chunk in ids.chunks(MEMBER_REQUEST_CHUNK) {
                self.send(Cmd::Gateway(net::request_guild_members(
                    &gid,
                    None,
                    Some(chunk),
                    0,
                    false,
                )));
            }
        }
    }
}

fn patch(m: &mut Message, found: &HashMap<&str, &Member>) -> bool {
    if m.member.is_some() {
        return false;
    }
    let Some(member) = found.get(m.author.id.as_str()) else {
        return false;
    };
    m.member = Some(strip_user(member));
    true
}

/// メッセージに付ける member には user を入れない（Discord の形と同じ。author と重複する）
impl App {
    /// GUILD_MEMBER_UPDATE: 手元のメンバーと、その人のメッセージに付けた情報を新しくする
    /// （ニックネーム・ロールの色・サーバー別アバターが古いまま残らないように）
    pub(super) fn apply_member_update(&mut self, gid: &str, member: Member) {
        let Some(uid) = member.user.as_ref().map(|u| u.id.clone()) else {
            return;
        };
        if let Some(voice) = self
            .voice_states
            .get_mut(&uid)
            .filter(|v| v.guild_id.as_deref() == Some(gid))
        {
            voice.nick.clone_from(&member.nick);
            voice.user.clone_from(&member.user);
        }
        if let Some(list) = self.members.get_mut(gid) {
            if let Some(m) = list
                .iter_mut()
                .find(|m| m.user.as_ref().is_some_and(|u| u.id == uid))
            {
                *m = member.clone();
                self.member_ver += 1;
            }
        }
        let stripped = strip_user(&member);
        // そのサーバーのチャンネルは一度だけ集める（読み込んだチャンネルごとに全サーバーをなめない）
        let guild_channels: HashSet<&str> = self
            .channels
            .get(gid)
            .into_iter()
            .chain(self.threads.get(gid))
            .flatten()
            .map(|c| c.id.as_str())
            .collect();
        let mut changed = Vec::new();
        for (cid, list) in self.messages.iter_mut() {
            if !guild_channels.contains(cid.as_str()) {
                continue;
            }
            let mut hit = false;
            for m in list.iter_mut() {
                if m.author.id == uid && m.member.is_some() {
                    m.member = Some(stripped.clone());
                    hit = true;
                }
            }
            if hit {
                changed.push(cid.clone());
            }
        }
        for cid in changed {
            self.bump_channel(&cid);
        }
    }
}

fn strip_user(m: &Member) -> Member {
    Member {
        user: None,
        ..m.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, author: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": id, "channel_id": "c1", "content": "",
            "timestamp": "2026-01-01T00:00:00+00:00",
            "author": {"id": author, "username": author},
        }))
        .unwrap()
    }

    fn member(id: &str, nick: &str) -> Member {
        serde_json::from_value(serde_json::json!({
            "user": {"id": id, "username": id}, "nick": nick, "roles": ["r1"],
        }))
        .unwrap()
    }

    #[test]
    fn rest_messages_get_known_members_and_ask_once_for_the_rest() {
        let mut app = App::default();
        let (_, ev) = std::sync::mpsc::channel();
        let (cmd, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.backend = Some(Backend { cmd, ev });
        app.channels.insert(
            "g1".into(),
            vec![serde_json::from_value(serde_json::json!({"id":"c1","type":0})).unwrap()],
        );
        app.members.insert("g1".into(), vec![member("u1", "known")]);
        let mut list = vec![msg("1", "u1"), msg("2", "u2"), msg("3", "u2")];
        app.fill_message_members("c1", &mut list);
        assert_eq!(
            list[0].member.as_ref().unwrap().nick.as_deref(),
            Some("known")
        );
        assert!(list[0].member.as_ref().unwrap().user.is_none());
        assert!(list[1].member.is_none());
        let Cmd::Gateway(v) = rx.try_recv().unwrap() else {
            panic!("op 8 を送る")
        };
        assert_eq!(v["op"], 8);
        assert_eq!(v["d"]["user_ids"], serde_json::json!(["u2"]));
        // 同じ人は二度聞かない
        let mut again = vec![msg("4", "u2")];
        app.fill_message_members("c1", &mut again);
        assert!(rx.try_recv().is_err());
        // 届いたら読み込み済みのメッセージに書き足す
        app.messages.insert("c1".into(), list);
        app.apply_requested_members("g1", &[member("u2", "later")]);
        let stored = &app.messages["c1"];
        assert_eq!(
            stored[1].member.as_ref().unwrap().nick.as_deref(),
            Some("later")
        );
        assert_eq!(stored[2].member.as_ref().unwrap().roles, ["r1"]);
        // DM（サーバーのないチャンネル）は何もしない
        let mut dm = vec![msg("9", "u9")];
        app.fill_message_members("dm", &mut dm);
        assert!(dm[0].member.is_none() && rx.try_recv().is_err());
    }

    #[test]
    fn voice_members_without_member_get_names_from_guild_members() {
        let mut app = App::default();
        let (_, ev) = std::sync::mpsc::channel();
        let (cmd, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.backend = Some(Backend { cmd, ev });
        app.members.insert("g1".into(), vec![member("u1", "nick1")]);
        // READY / GUILD_CREATE の voice state には member が付かない
        let vs = |u: &str| {
            VoiceState::parse(
                &serde_json::json!({"user_id": u, "channel_id": "v1"}),
                Some("g1"),
            )
            .unwrap()
        };
        let (known, unknown) = (vs("u1"), vs("u2"));
        let u = app.voice_user(&known);
        assert_eq!(u.as_ref().map(|u| u.id.as_str()), Some("u1"));
        assert_eq!(app.voice_name(&known, u.as_ref()), "nick1");
        assert_eq!(app.voice_name(&unknown, None), "u2");
        app.me = member("u2", "").user;
        app.request_voice_members(&[known.clone(), unknown.clone(), unknown.clone()]);
        let Cmd::Gateway(v) = rx.try_recv().unwrap() else {
            panic!("op 8 を送る")
        };
        assert_eq!(v["d"]["user_ids"], serde_json::json!(["u2"]));
        assert!(rx.try_recv().is_err());
        // 届いたら名前が出る
        app.members.get_mut("g1").unwrap().push(member("u2", ""));
        let m2 = &mut app.members.get_mut("g1").unwrap()[1];
        m2.nick = None;
        m2.user.as_mut().unwrap().global_name = Some("表示名2".into());
        let u = app.voice_user(&unknown);
        assert_eq!(app.voice_name(&unknown, u.as_ref()), "表示名2");
        // VOICE_STATE_UPDATE の member のニックネームを使う
        let upd = VoiceState::parse(
            &serde_json::json!({"user_id": "u3", "channel_id": "v1", "guild_id": "g1",
                "member": {"nick": "n3", "user": {"id": "u3", "username": "name3"}}}),
            None,
        )
        .unwrap();
        assert_eq!(app.voice_name(&upd, upd.user.as_ref()), "n3");
        app.voice_states.insert("u3".into(), upd);
        let mut updated = member("u3", "renamed");
        for nick in [Some("renamed"), None] {
            updated.nick = nick.map(str::to_owned);
            app.apply_member_update("g1", updated.clone());
            let voice = &app.voice_states["u3"];
            let user = app.voice_user(voice).unwrap();
            assert_eq!(
                app.voice_name(voice, Some(&user)),
                nick.unwrap_or(user.display())
            );
        }
    }
}
