//! 画面確認用のデモ接続（RISCORD_DEMO=1 で起動したとき）。Discord には一切つながず、
//! 手元で作ったサーバー・DM・メッセージ・メンバーを返す。実アカウントに触れずに見た目を確かめるため。
use std::sync::mpsc::{self, Receiver};

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use crate::model::{Channel, Guild, Member, Message, Presence, Role, User};
use crate::net::{self, Cmd, Event};
use crate::wake::Waker;

pub fn enabled() -> bool {
    std::env::var_os("RISCORD_DEMO").is_some_and(|v| !v.is_empty())
}

fn user(id: &str, name: &str) -> User {
    User {
        id: id.into(),
        username: name.into(),
        global_name: Some(name.into()),
        avatar: None,
        premium_type: None,
        bot: false,
        avatar_decoration_data: None,
        public_flags: 0,
    }
}

fn channel(id: &str, kind: u8, name: &str, parent: Option<&str>, position: i32) -> Channel {
    serde_json::from_value(serde_json::json!({
        "id": id, "type": kind, "name": name, "parent_id": parent, "position": position,
        "last_message_id": "1300",
    }))
    .unwrap()
}

fn message(id: u64, channel: &str, author: &User, content: &str, minutes_ago: i64) -> Message {
    let at = chrono::Utc::now() - chrono::Duration::minutes(minutes_ago);
    serde_json::from_value(serde_json::json!({
        "id": id.to_string(), "channel_id": channel,
        "author": { "id": author.id, "username": author.username, "global_name": author.global_name },
        "content": content, "timestamp": at.to_rfc3339(),
        "mentions": [{ "id": "2", "username": "sakura", "global_name": "さくら" }],
    }))
    .unwrap()
}

/// 通話の記録。seconds が無ければ、まだ続いている通話
fn call(
    channel: &str,
    author: &User,
    participants: &[&str],
    minutes_ago: i64,
    seconds: Option<i64>,
) -> Message {
    let at = chrono::Utc::now() - chrono::Duration::minutes(minutes_ago);
    let ended = seconds.map(|s| (at + chrono::Duration::seconds(s)).to_rfc3339());
    serde_json::from_value(serde_json::json!({
        "id": "0", "channel_id": channel, "type": 3,
        "author": { "id": author.id, "username": author.username, "global_name": author.global_name },
        "timestamp": at.to_rfc3339(),
        "call": { "participants": participants, "ended_timestamp": ended },
    }))
    .unwrap()
}

pub fn spawn(waker: Waker) -> (UnboundedSender<Cmd>, Receiver<Event>) {
    let (cmd_tx, mut cmd_rx) = unbounded_channel();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let send = |e: Event| {
            let _ = tx.send(e);
            waker.wake();
        };
        let me = user("1", tr!("どんぐり", "Donguri", "橡果"));
        let others = [
            user("2", tr!("さくら", "Sakura", "樱花")),
            user("3", tr!("たろう", "Taro", "太郎")),
            user(
                "4",
                tr!(
                    "とても長い名前のユーザーさんです",
                    "A user with a really long name",
                    "一位名字非常长的用户"
                ),
            ),
        ];
        let guild: Guild = serde_json::from_value(
            serde_json::json!({ "id": "100", "name": "デモサーバー", "permissions": "8" }),
        )
        .unwrap();
        let guild2: Guild = serde_json::from_value(
            serde_json::json!({ "id": "101", "name": "ゲーム部", "permissions": "8" }),
        )
        .unwrap();
        let roles: Vec<Role> = serde_json::from_value(serde_json::json!([
            { "id": "100", "name": "@everyone", "color": 0, "position": 0, "permissions": "8" },
            { "id": "500", "name": "管理者", "color": 0xe67e22, "position": 2, "hoist": true, "permissions": "8" },
        ]))
        .unwrap();
        let dm: Channel = serde_json::from_value(serde_json::json!({
            "id": "900", "type": 1, "last_message_id": "1300",
            "recipients": [{ "id": "2", "username": "sakura", "global_name": "さくら" }],
        }))
        .unwrap();
        send(Event::Me(me.clone()));
        send(Event::Guilds(vec![guild, guild2]));
        send(Event::Dms(vec![dm]));
        send(Event::Presences(vec![
            (
                "1".into(),
                Presence {
                    status: "online".into(),
                    activity: None,
                    ..Default::default()
                },
            ),
            (
                "2".into(),
                Presence {
                    status: "idle".into(),
                    activity: Some(
                        tr!("プレイ中: パズル", "Playing: Puzzle", "正在玩：拼图").into(),
                    ),
                    ..Default::default()
                },
            ),
            (
                "3".into(),
                Presence {
                    status: "dnd".into(),
                    activity: None,
                    ..Default::default()
                },
            ),
        ]));
        // サーバーアイコンのメンション数の印を見るための未読メンション
        send(Event::ReadyExtra(serde_json::json!({
            "channel_guild": { "10011": "100", "10111": "101" },
            "read_state": { "entries": [
                { "id": "10011", "mention_count": 3 },
                { "id": "10111", "mention_count": 12 },
                { "id": "900", "mention_count": 1 },
            ] },
        })));
        send(Event::GatewayReady);
        send(Event::Status(crate::net::STATUS_CONNECTED.into()));
        let mut next = 2000u64;
        let mut messages = std::collections::HashMap::<String, Vec<Message>>::new();
        let mut initialized = std::collections::HashSet::<String>::new();
        while let Some(c) = cmd_rx.blocking_recv() {
            match c {
                Cmd::LoadGuildChannels(gid) => {
                    let p = |s: &str| format!("{gid}{s}");
                    let chans = vec![
                        channel(
                            &p("10"),
                            4,
                            tr!("テキストチャンネル", "Text Channels", "文字频道"),
                            None,
                            0,
                        ),
                        channel(
                            &p("11"),
                            0,
                            tr!("一般", "general", "综合"),
                            Some(&p("10")),
                            0,
                        ),
                        channel(&p("12"), 0, tr!("雑談", "chat", "闲聊"), Some(&p("10")), 1),
                        channel(
                            &p("20"),
                            4,
                            tr!("ボイスチャンネル", "Voice Channels", "语音频道"),
                            None,
                            1,
                        ),
                        channel(
                            &p("21"),
                            2,
                            tr!("ロビー", "Lobby", "大厅"),
                            Some(&p("20")),
                            0,
                        ),
                    ];
                    send(Event::GuildRoles(gid.clone(), roles.clone()));
                    send(Event::GuildChannels(gid, chans));
                }
                Cmd::LoadMessages(cid) => {
                    if initialized.contains(&cid) {
                        send(Event::Messages(
                            cid.clone(),
                            messages.get(&cid).cloned().unwrap_or_default(),
                        ));
                        continue;
                    }
                    let mut list = vec![
                        message(1200, &cid, &others[0], tr!("おはようございます！ **今日** もよろしくお願いします", "Good morning! Let's have a great day **today** too", "早上好！**今天**也请多关照"), 60 * 26),
                        message(1201, &cid, &others[1], tr!("<@2> 昨日のリンク https://example.com/page です", "<@2> Here's yesterday's link https://example.com/page", "<@2> 这是昨天的链接 https://example.com/page"), 60 * 25),
                        call(&cid, &others[0], &["2"], 60 * 24, Some(5)),
                        call(&cid, &others[0], &["1", "2"], 60 * 2, Some(60 * 72)),
                        message(1202, &cid, &me, tr!("ありがとう！", "Thanks!", "谢谢！"), 30),
                        message(1203, &cid, &me, tr!("あとで見ます", "I'll check it later", "我稍后再看"), 29),
                        message(1204, &cid, &others[2], tr!("名前が長い人のメッセージ。折り返しの確認用に少し長めの文章を書いておきます。ここまで書けば十分に長いはずです。", "A message from someone with a long name. This is a slightly longer text to check wrapping. This should be long enough by now.", "一位名字很长的用户发的消息。为了确认换行效果，这里写了稍长的一段文字。写到这里应该足够长了。"), 5),
                        message(1205, &cid, &others[0], tr!("# 見出し\n*斜体* __下線__ ~~打ち消し~~ `let x = 1;` ||ひみつ|| snake_case_name\n- 箇条書き\n- **太字** の項目\n> 引用の行\n> 続き\n-# 小さい文字", "# Heading\n*italic* __underline__ ~~strikethrough~~ `let x = 1;` ||secret|| snake_case_name\n- Bullet\n- An item in **bold**\n> A quoted line\n> continued\n-# Small text", "# 标题\n*斜体* __下划线__ ~~删除线~~ `let x = 1;` ||秘密|| snake_case_name\n- 列表项\n- **粗体**的项目\n> 引用的一行\n> 续行\n-# 小号文字"), 4),
                        message(1206, &cid, &others[1], tr!("こう書きます\n```rust\nfn main() {\n    println!(\"こんにちは\");\n}\n```\n以上です", "You write it like this\n```rust\nfn main() {\n    println!(\"Hello\");\n}\n```\nThat's all", "这样写\n```rust\nfn main() {\n    println!(\"你好\");\n}\n```\n就这些"), 3),
                    ];
                    let mut reply = message(
                        1207,
                        &cid,
                        &me,
                        tr!("返信です", "This is a reply", "这是一条回复"),
                        2,
                    );
                    reply.referenced_message = Some(Box::new(message(1205, &cid, &others[0], tr!("# 見出し\n**太字** *斜体* ~~打ち消し~~ `let x = 1;` ||ひみつ|| https://example.com/a_b\n```rust\nfn main() {}\n```\n長い返信元は1行に収めて、はみ出した分は切ります。ここからは幅を超えるための文章です。まだ続きます。もう少し続きます。これくらいあれば十分に長いはずです。さらに念のためもう一文だけ足しておきます。", "# Heading\n**bold** *italic* ~~strikethrough~~ `let x = 1;` ||secret|| https://example.com/a_b\n```rust\nfn main() {}\n```\nA long replied-to message fits on one line and the overflow is cut off. This text is here to exceed the width. It keeps going. A bit more. This should be long enough. And one more sentence just in case.", "# 标题\n**粗体** *斜体* ~~删除线~~ `let x = 1;` ||秘密|| https://example.com/a_b\n```rust\nfn main() {}\n```\n较长的被回复消息会收在一行内，超出部分会被截断。下面这段文字是为了超出宽度而写的。还在继续。再多一点。这样应该足够长了。保险起见再加一句。"), 4)));
                    list.push(reply);
                    list.push(call(&cid, &others[1], &["1", "3"], 1, None));
                    for (i, m) in list.iter_mut().enumerate() {
                        m.id = format!("{}", 1200 + i);
                    }
                    if let Some(existing) = messages.remove(&cid) {
                        list.extend(existing);
                    }
                    initialized.insert(cid.clone());
                    messages.insert(cid.clone(), list.clone());
                    send(Event::Messages(cid, list));
                }
                Cmd::LoadOlder { channel_id, before } => send(Event::OlderMessages {
                    channel_id,
                    before,
                    messages: Some(vec![]),
                }),
                Cmd::SubscribeMembers { guild_id, .. } => {
                    let mut all = vec![me.clone()];
                    all.extend(others.iter().cloned());
                    let members: Vec<Member> = all
                        .iter()
                        .map(|u| Member {
                            communication_disabled_until: None,
                            user: Some(u.clone()),
                            nick: None,
                            avatar: None,
                            avatar_decoration_data: None,
                            roles: if u.id == "2" {
                                vec!["500".into()]
                            } else {
                                vec![]
                            },
                        })
                        .collect();
                    send(Event::GuildMembers(guild_id.clone(), members));
                    send(Event::MemberList {
                        guild_id,
                        list_id: "demo".into(),
                        groups: vec![
                            ("500".into(), 1),
                            ("online".into(), 2),
                            ("offline".into(), 1),
                        ],
                        ops: vec![net::ListOp::Sync {
                            range: [0, 99],
                            items: vec![
                                net::ListItem::Group("500".into(), 0),
                                net::ListItem::Member("2".into()),
                                net::ListItem::Group("online".into(), 0),
                                net::ListItem::Member("1".into()),
                                net::ListItem::Member("3".into()),
                                net::ListItem::Group("offline".into(), 0),
                                net::ListItem::Member("4".into()),
                            ],
                        }],
                    });
                }
                Cmd::Send {
                    id: send_id,
                    channel_id,
                    content,
                    ..
                } => {
                    next += 1;
                    let m = message(next, &channel_id, &me, &content, 0);
                    messages
                        .entry(channel_id.clone())
                        .or_default()
                        .push(m.clone());
                    send(Event::ComposeResult {
                        id: send_id,
                        channel_id,
                        result: Ok(Some(m)),
                    });
                }
                Cmd::Edit {
                    send_id,
                    channel_id,
                    id,
                    content,
                    ..
                } => {
                    let result = messages
                        .get_mut(&channel_id)
                        .and_then(|list| list.iter_mut().find(|m| m.id == id))
                        .map(|m| {
                            m.content = content;
                            m.edited_timestamp = Some(chrono::Utc::now().to_rfc3339());
                            m.clone()
                        })
                        .ok_or(())
                        .map(Some);
                    send(Event::ComposeResult {
                        id: send_id,
                        channel_id,
                        result,
                    });
                }
                Cmd::Delete { channel_id, id } => {
                    if let Some(list) = messages.get_mut(&channel_id) {
                        list.retain(|m| m.id != id);
                    }
                    send(Event::MessageDelete { channel_id, id });
                }
                _ => {}
            }
        }
    });
    (cmd_tx, rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn message_changes_survive_reload_in_each_channel() {
        let (tx, rx) = spawn(Waker::default());
        let receive = || {
            rx.recv_timeout(Duration::from_secs(2))
                .expect("demo response")
        };
        while !matches!(receive(), Event::GatewayReady) {}
        let load = |id: &str| tx.send(Cmd::LoadMessages(id.into())).unwrap();
        load("900");
        while !matches!(receive(), Event::Messages(_, _)) {}
        tx.send(Cmd::Send {
            id: 1,
            channel_id: "900".into(),
            content: "first".into(),
            reply_to: None,
            files: vec![],
            extra: Default::default(),
        })
        .unwrap();
        let id = loop {
            if let Event::ComposeResult {
                result: Ok(Some(m)),
                ..
            } = receive()
            {
                break m.id;
            }
        };
        tx.send(Cmd::Edit {
            send_id: 2,
            channel_id: "900".into(),
            id: id.clone(),
            content: "edited".into(),
            files: vec![],
        })
        .unwrap();
        loop {
            if let Event::ComposeResult {
                result: Ok(Some(m)),
                ..
            } = receive()
            {
                assert_eq!(m.content, "edited");
                break;
            }
        }
        load("900");
        loop {
            if let Event::Messages(_, list) = receive() {
                assert!(list.iter().any(|m| m.id == id && m.content == "edited"));
                break;
            }
        }
        tx.send(Cmd::Delete {
            channel_id: "900".into(),
            id: id.clone(),
        })
        .unwrap();
        while !matches!(receive(), Event::MessageDelete { .. }) {}
        load("900");
        loop {
            if let Event::Messages(_, list) = receive() {
                assert!(!list.iter().any(|m| m.id == id));
                break;
            }
        }
        load("other");
        loop {
            if let Event::Messages(_, list) = receive() {
                assert!(!list.is_empty());
                break;
            }
        }
        tx.send(Cmd::Send {
            id: 1,
            channel_id: "new".into(),
            content: "before load".into(),
            reply_to: None,
            files: vec![],
            extra: Default::default(),
        })
        .unwrap();
        while !matches!(receive(), Event::ComposeResult { .. }) {}
        load("new");
        loop {
            if let Event::Messages(_, list) = receive() {
                assert!(list.len() > 1);
                assert!(list.iter().any(|m| m.content == "before load"));
                break;
            }
        }
    }
}
