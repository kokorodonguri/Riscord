//! ゲートウェイ（READY とその後のイベント）で届いた、サーバーのチャンネル・ロール・自分のロール。
//! サーバーを開くたび・ロールが変わるたびに REST で取り直さずに済むよう、手元で最新に保つ。
//! 中身が欠けていて読めなかったサーバーは置かない（使う側が REST で取る）
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;

use super::ReadyMember;
use crate::model::{Channel, Role};

#[derive(Clone)]
pub struct StoredGuild {
    pub channels: Vec<Channel>,
    pub roles: Vec<Role>,
    pub my_roles: Vec<String>,
    pub owner: bool,
}

#[derive(Default)]
struct State {
    me: String,
    guilds: HashMap<String, StoredGuild>,
}

#[derive(Default)]
pub struct GuildStore {
    state: Mutex<State>,
    /// READY を受け取ったか
    ready: tokio::sync::watch::Sender<bool>,
}

#[derive(Deserialize)]
struct Ready<'a> {
    user: UserId,
    #[serde(borrow, default)]
    guilds: Vec<&'a RawValue>,
    #[serde(default)]
    merged_members: Vec<Vec<ReadyMember>>,
}

#[derive(Deserialize)]
struct UserId {
    id: String,
}

#[derive(Default, Deserialize)]
struct Properties {
    #[serde(default)]
    owner_id: Option<String>,
}

/// channels と roles は省略不可（無ければ読めなかったものとして扱う）
#[derive(Deserialize)]
struct FullGuild {
    id: String,
    channels: Vec<Channel>,
    roles: Vec<Role>,
    #[serde(default)]
    members: Vec<ReadyMember>,
    #[serde(default)]
    owner_id: Option<String>,
    #[serde(default)]
    properties: Option<Properties>,
    #[serde(default)]
    data_mode: Option<String>,
}

fn parse_guild(
    raw: &str,
    me: &str,
    merged: Option<&[ReadyMember]>,
) -> Option<(String, StoredGuild)> {
    let g: FullGuild = serde_json::from_str(raw).ok()?;
    // @everyone（ID がサーバーと同じ）は必ずある。無いなら一部だけが届いている
    if g.data_mode.as_deref() == Some("partial") || !g.roles.iter().any(|r| r.id == g.id) {
        return None;
    }
    let me_id = Value::from(me);
    let my_roles = merged
        .into_iter()
        .flatten()
        .chain(&g.members)
        .find(|m| m.is(&me_id))?
        .roles
        .iter()
        .filter_map(|r| r.as_str().map(str::to_owned))
        .collect();
    let owner_id = g.owner_id.or_else(|| g.properties?.owner_id)?;
    Some((
        g.id,
        StoredGuild {
            channels: g.channels,
            roles: g.roles,
            my_roles,
            owner: owner_id == me,
        },
    ))
}

impl GuildStore {
    pub fn get(&self, guild_id: &str) -> Option<StoredGuild> {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.guilds.get(guild_id).cloned()
    }

    pub fn roles(&self, guild_id: &str) -> Option<Vec<Role>> {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.guilds.get(guild_id).map(|g| g.roles.clone())
    }

    /// 起動直後で READY がまだなら、limit まで待つ
    pub async fn wait_ready(&self, limit: Duration) {
        let mut rx = self.ready.subscribe();
        let _ = tokio::time::timeout(limit, rx.wait_for(|ready| *ready)).await;
    }

    /// ゲートウェイのイベントを当てる。画面に渡すより先に呼ぶ
    pub fn apply(&self, t: &str, raw: &str) {
        match t {
            "READY" => {
                let mut guilds = HashMap::new();
                let mut me = String::new();
                if let Ok(r) = serde_json::from_str::<Ready>(raw) {
                    me = r.user.id;
                    guilds.extend(r.guilds.iter().enumerate().filter_map(|(i, g)| {
                        let merged = r.merged_members.get(i).map(Vec::as_slice);
                        parse_guild(g.get(), &me, merged)
                    }));
                }
                *self.state.lock().unwrap_or_else(|e| e.into_inner()) = State { me, guilds };
                self.ready.send_replace(true);
            }
            "GUILD_CREATE" => {
                let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((id, g)) = parse_guild(raw, &s.me, None) {
                    s.guilds.insert(id, g);
                }
            }
            "MESSAGE_CREATE" => self.on_message(raw),
            "GUILD_UPDATE"
            | "GUILD_DELETE"
            | "GUILD_ROLE_CREATE"
            | "GUILD_ROLE_UPDATE"
            | "GUILD_ROLE_DELETE"
            | "GUILD_MEMBER_UPDATE"
            | "CHANNEL_CREATE"
            | "CHANNEL_UPDATE"
            | "CHANNEL_DELETE" => {
                if let Ok(d) = serde_json::from_str::<Value>(raw) {
                    self.on_change(t, d);
                }
            }
            _ => {}
        }
    }

    /// 最新のメッセージ ID を進める（未読の判定に使う）
    fn on_message(&self, raw: &str) {
        #[derive(Deserialize)]
        struct Created {
            id: String,
            channel_id: String,
            guild_id: Option<String>,
        }
        let Ok(m) = serde_json::from_str::<Created>(raw) else {
            return;
        };
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = m
            .guild_id
            .and_then(|g| s.guilds.get_mut(&g))
            .and_then(|g| g.channels.iter_mut().find(|c| c.id == m.channel_id))
        {
            c.last_message_id = Some(m.id);
        }
    }

    fn on_change(&self, t: &str, mut d: Value) {
        let key = if matches!(t, "GUILD_UPDATE" | "GUILD_DELETE") {
            "id"
        } else {
            "guild_id"
        };
        let Some(gid) = d[key].as_str().map(str::to_owned) else {
            return;
        };
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let State { me, guilds } = &mut *s;
        let Some(g) = guilds.get_mut(&gid) else {
            return;
        };
        // 読めない変更が来たサーバーは手元の内容が古くなるので捨て、次は REST で取る
        let understood = match t {
            "GUILD_DELETE" => false,
            "GUILD_UPDATE" => {
                if let Some(owner) = d["owner_id"].as_str() {
                    g.owner = owner == me;
                }
                true
            }
            "GUILD_ROLE_DELETE" => match d["role_id"].as_str() {
                Some(id) => {
                    g.roles.retain(|r| r.id != id);
                    g.my_roles.retain(|r| r != id);
                    true
                }
                None => false,
            },
            "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" => {
                match serde_json::from_value::<Role>(d["role"].take()) {
                    Ok(role) => {
                        match g.roles.iter_mut().find(|r| r.id == role.id) {
                            Some(old) => *old = role,
                            None => g.roles.push(role),
                        }
                        true
                    }
                    Err(_) => false,
                }
            }
            "GUILD_MEMBER_UPDATE" => {
                if d["user"]["id"].as_str() != Some(me.as_str()) {
                    return;
                }
                match serde_json::from_value(d["roles"].take()) {
                    Ok(roles) => {
                        g.my_roles = roles;
                        true
                    }
                    Err(_) => false,
                }
            }
            "CHANNEL_DELETE" => match d["id"].as_str() {
                Some(id) => {
                    g.channels.retain(|c| c.id != id);
                    true
                }
                None => false,
            },
            _ => match serde_json::from_value::<Channel>(d) {
                Ok(mut channel) => {
                    match g.channels.iter_mut().find(|c| c.id == channel.id) {
                        Some(old) => {
                            // 変更の知らせには最新のメッセージ ID が無いことがある
                            if channel.last_message_id.is_none() {
                                channel.last_message_id = old.last_message_id.take();
                            }
                            *old = channel;
                        }
                        None => g.channels.push(channel),
                    }
                    true
                }
                Err(_) => false,
            },
        };
        if !understood {
            guilds.remove(&gid);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    pub fn ready() -> String {
        json!({
            "user": { "id": "9" },
            "guilds": [
                {
                    "id": "1", "properties": { "owner_id": "5" },
                    "roles": [
                        { "id": "1", "name": "@everyone", "permissions": "1024" },
                        { "id": "2", "name": "mod", "permissions": "0" }
                    ],
                    "channels": [
                        { "id": "10", "type": 0, "name": "open", "last_message_id": "100" },
                        { "id": "11", "type": 0, "name": "hidden", "permission_overwrites": [
                            { "id": "1", "type": 0, "allow": "0", "deny": "1024" },
                            { "id": "2", "type": 0, "allow": "1024", "deny": "0" }
                        ] }
                    ]
                },
                // ロールが届いていないサーバー
                { "id": "3", "owner_id": "9", "channels": [] }
            ],
            "merged_members": [
                [{ "user_id": "9", "roles": [] }],
                [{ "user_id": "9", "roles": [] }]
            ]
        })
        .to_string()
    }

    #[test]
    fn ready_fills_complete_guilds_only() {
        let s = GuildStore::default();
        s.apply("READY", &ready());
        let g = s.get("1").unwrap();
        assert_eq!((g.channels.len(), g.roles.len(), g.owner), (2, 2, false));
        assert!(s.get("3").is_none());
        // 一からつながり直したら、前の内容は残さない
        s.apply("READY", r#"{"user":{"id":"9"},"guilds":[]}"#);
        assert!(s.get("1").is_none());
    }

    #[test]
    fn events_keep_the_guild_current() {
        let s = GuildStore::default();
        s.apply("READY", &ready());
        let ev = |t: &str, d: Value| s.apply(t, &d.to_string());
        ev(
            "MESSAGE_CREATE",
            json!({"id":"200","channel_id":"10","guild_id":"1"}),
        );
        ev(
            "CHANNEL_UPDATE",
            json!({"id":"10","guild_id":"1","type":0,"name":"renamed"}),
        );
        ev(
            "CHANNEL_CREATE",
            json!({"id":"12","guild_id":"1","type":0,"name":"new"}),
        );
        ev("CHANNEL_DELETE", json!({"id":"11","guild_id":"1","type":0}));
        ev(
            "GUILD_MEMBER_UPDATE",
            json!({"guild_id":"1","user":{"id":"9"},"roles":["2"]}),
        );
        ev(
            "GUILD_MEMBER_UPDATE",
            json!({"guild_id":"1","user":{"id":"8"},"roles":["7"]}),
        );
        ev(
            "GUILD_ROLE_UPDATE",
            json!({"guild_id":"1","role":{"id":"2","name":"admin"}}),
        );
        ev("GUILD_UPDATE", json!({"id":"1","owner_id":"9"}));
        let g = s.get("1").unwrap();
        let names: Vec<_> = g
            .channels
            .iter()
            .filter_map(|c| c.name.as_deref())
            .collect();
        assert_eq!(names, ["renamed", "new"]);
        assert_eq!(g.channels[0].last_message_id.as_deref(), Some("200"));
        assert_eq!(g.my_roles, ["2"]);
        assert_eq!(g.roles[1].name, "admin");
        assert!(g.owner);
        ev("GUILD_ROLE_DELETE", json!({"guild_id":"1","role_id":"2"}));
        assert!(s.get("1").unwrap().my_roles.is_empty());
        // 読めない変更が来たら捨てて、REST に任せる
        ev(
            "CHANNEL_UPDATE",
            json!({"id":"10","guild_id":"1","type":"?"}),
        );
        assert!(s.get("1").is_none());
    }
}
