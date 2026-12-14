//! Fluxer と Discord のゲートウェイの形の違いを吸収する。
//! 受け取ったイベントは Discord の形に直してから今までの dispatch に渡し、
//! 送るコマンドは Discord の形で作ったものを Fluxer の形に直して送る（GatewaySession::outgoing）。
//!
//! 形の出典は docs.fluxer.com の /gateway/events/・/gateway/commands/（2026-12 時点）
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Fluxer に送ってよいコマンドだけ残し、形を直す。None は送らない（Fluxer に無い Discord のコマンド）
pub fn outgoing(mut cmd: Value) -> Option<Value> {
    match cmd["op"].as_u64()? {
        // 自分の見え方: Fluxer にアクティビティは無い（status・afk・custom_status だけ）
        3 => {
            let d = &cmd["d"];
            Some(json!({
                "op": 3,
                "d": { "status": d["status"].clone(), "afk": d["afk"].as_bool().unwrap_or(false) }
            }))
        }
        // VC の状態はそのまま（connection_id は voice 側で付ける）
        4 => Some(cmd),
        // メンバーの取得は同じ形
        8 => Some(cmd),
        // メンバー一覧の購読: Discord の op 37 → Fluxer の op 14（Lazy Request）
        37 => {
            let subs = cmd["d"]["subscriptions"].as_object_mut()?;
            let mut out = Map::new();
            for (gid, s) in subs.iter_mut() {
                let mut g = Map::new();
                g.insert("active".into(), true.into());
                g.insert(
                    "typing".into(),
                    s["typing"].as_bool().unwrap_or(true).into(),
                );
                if let Some(chans) = s.get_mut("channels").map(Value::take) {
                    if chans.as_object().is_some_and(|c| !c.is_empty()) {
                        g.insert("member_list_channels".into(), chans);
                    }
                }
                out.insert(gid.clone(), Value::Object(g));
            }
            Some(json!({ "op": 14, "d": { "subscriptions": out } }))
        }
        // そのほか（Discord の通話・Go Live・検索など）は Fluxer では別の意味の番号なので送らない
        _ => None,
    }
}

/// identify の d（Fluxer の形）
pub fn identify(token: &str, status: &str) -> Value {
    json!({
        "token": token,
        "properties": { "os": std::env::consts::OS, "browser": "Riscord", "device": "" },
        "presence": { "status": status, "afk": false },
    })
}

/// Fluxer のプレゼンス（status・mobile・afk・custom_status）を Discord の形（activities・client_status）にする
fn presence(p: &mut Value) {
    if !p.is_object() {
        return;
    }
    let status = p["status"].as_str().unwrap_or("offline").to_string();
    if p.get("activities").is_none() {
        let cs = &p["custom_status"];
        let activities = if cs.is_object()
            && (cs["text"].is_string() || cs["emoji_name"].is_string())
        {
            let mut a = json!({ "type": 4, "name": "Custom Status", "state": cs["text"].clone() });
            if cs["emoji_name"].is_string() || cs["emoji_id"].is_string() {
                a["emoji"] = json!({
                    "name": cs["emoji_name"].clone(),
                    "id": cs["emoji_id"].clone(),
                    "animated": cs["emoji_animated"].as_bool().unwrap_or(false),
                });
            }
            vec![a]
        } else {
            Vec::new()
        };
        p["activities"] = Value::Array(activities);
    }
    if p.get("client_status").is_none() && status != "offline" {
        let key = if p["mobile"].as_bool() == Some(true) {
            "mobile"
        } else {
            "desktop"
        };
        p["client_status"] = json!({ key: status });
    }
}

/// 受け取ったイベントを Discord の形に直す
pub fn incoming(t: &str, d: &mut Value) {
    match t {
        "READY" => ready(d),
        "PRESENCE_UPDATE" => presence(d),
        "GUILD_MEMBERS_CHUNK" => {
            for p in d["presences"].as_array_mut().into_iter().flatten() {
                presence(p);
            }
        }
        "GUILD_MEMBER_LIST_UPDATE" => {
            for op in d["ops"].as_array_mut().into_iter().flatten() {
                for item in op["items"].as_array_mut().into_iter().flatten() {
                    if let Some(m) = item.get_mut("member") {
                        // 一覧の人のプレゼンスは member.presence に入る（Discord と同じ場所）
                        let uid = m["user"]["id"].clone();
                        if let Some(p) = m.get_mut("presence") {
                            if p.get("user").is_none() {
                                p["user"] = json!({ "id": uid });
                            }
                            presence(p);
                        }
                    }
                }
            }
        }
        "USER_GUILD_SETTINGS_UPDATE" => guild_settings(d),
        _ => {}
    }
}

/// channel_overrides はチャンネル ID をキーにしたオブジェクトで、値に channel_id が無いので足す
fn guild_settings(s: &mut Value) {
    if let Some(o) = s["channel_overrides"].as_object_mut() {
        for (cid, v) in o.iter_mut() {
            if v.is_object() && v.get("channel_id").is_none() {
                v["channel_id"] = Value::from(cid.as_str());
            }
        }
    }
}

fn ready(d: &mut Value) {
    // 利用者の本体は最上位の users にまとめて入っている
    let users: HashMap<String, Value> = d["users"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|u| Some((u["id"].as_str()?.to_string(), u.clone())))
        .collect();
    let full = |u: &Value| -> Option<Value> {
        let id = u["id"].as_str().or(u.as_str())?;
        users.get(id).cloned()
    };
    // フレンド: user が無い（id がその人の ID）
    for r in d["relationships"].as_array_mut().into_iter().flatten() {
        let has_user = r["user"]["username"].is_string();
        if !has_user {
            if let Some(u) = r["id"].as_str().and_then(|id| users.get(id)).cloned() {
                r["user"] = u;
            } else if let Some(id) = r["id"].as_str() {
                r["user"] = json!({ "id": id, "username": id });
            }
        }
    }
    // DM の相手が ID だけのときは本体に置き換える
    for c in d["private_channels"].as_array_mut().into_iter().flatten() {
        for u in c["recipients"].as_array_mut().into_iter().flatten() {
            if !u["username"].is_string() {
                if let Some(f) = full(u) {
                    *u = f;
                }
            }
        }
    }
    // サーバーのメンバーの user も ID だけ
    for g in d["guilds"].as_array_mut().into_iter().flatten() {
        for m in g["members"].as_array_mut().into_iter().flatten() {
            if !m["user"]["username"].is_string() {
                if let Some(f) = full(&m["user"]) {
                    m["user"] = f;
                }
            }
        }
    }
    for p in d["presences"].as_array_mut().into_iter().flatten() {
        presence(p);
    }
    // 既読: Discord は read_state（{entries}）、Fluxer は read_states（配列）
    if d.get("read_state").is_none() {
        if let Some(rs) = d.get_mut("read_states").map(Value::take) {
            d["read_state"] = json!({ "entries": rs, "partial": false, "version": 0 });
        }
    }
    // 通知設定: Discord は {entries}、Fluxer は配列（App はどちらも読める）。上書き分の channel_id を足す
    let ugs = &mut d["user_guild_settings"];
    let entries = if ugs.is_array() {
        Some(ugs)
    } else {
        ugs.get_mut("entries")
    };
    for s in entries.and_then(Value::as_array_mut).into_iter().flatten() {
        guild_settings(s);
    }
}

/// REST の呼び出しを Fluxer の形に直す（パスと本文）。ほとんどは Discord と同じなのでそのまま
pub fn rest_route(
    method: &reqwest::Method,
    path: &str,
    body: Option<&Value>,
) -> (String, Option<Value>) {
    use reqwest::Method;
    let (p, query) = match path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path, None),
    };
    let seg: Vec<&str> = p.trim_start_matches('/').split('/').collect();
    let mut body = body.cloned();
    let new_path = match (method, seg.as_slice()) {
        // ピン留め: Discord は /messages/pins/{id}、Fluxer は /pins/{id}
        (&Method::PUT | &Method::DELETE, ["channels", c, "messages", "pins", m]) => {
            format!("/channels/{c}/pins/{m}")
        }
        // 自己紹介・代名詞: Discord は /users/@me/profile、Fluxer は /users/@me にまとまっている
        (&Method::PATCH, ["users", "@me", "profile"]) => "/users/@me".to_string(),
        // 既読: Discord の {token: null} は Fluxer に無い
        (&Method::POST, ["channels", _, "messages", _, "ack"]) => {
            if let Some(b) = body.as_mut().and_then(Value::as_object_mut) {
                b.remove("token");
            }
            p.to_string()
        }
        _ => p.to_string(),
    };
    let new_path = match query {
        Some(q) => format!("{new_path}?{q}"),
        None => new_path,
    };
    (new_path, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rest_paths_are_rewritten_only_where_they_differ() {
        use reqwest::Method;
        let (p, _) = rest_route(&Method::PUT, "/channels/1/messages/pins/2", None);
        assert_eq!(p, "/channels/1/pins/2");
        let (p, _) = rest_route(&Method::GET, "/channels/1/messages/pins?limit=50", None);
        assert_eq!(p, "/channels/1/messages/pins?limit=50");
        let (p, _) = rest_route(
            &Method::PATCH,
            "/users/@me/profile",
            Some(&json!({"bio": "x"})),
        );
        assert_eq!(p, "/users/@me");
        let (p, b) = rest_route(
            &Method::POST,
            "/channels/1/messages/2/ack",
            Some(&json!({"token": null})),
        );
        assert_eq!(p, "/channels/1/messages/2/ack");
        assert_eq!(b, Some(json!({})));
        let (p, _) = rest_route(&Method::GET, "/users/@me/guilds", None);
        assert_eq!(p, "/users/@me/guilds");
    }

    #[test]
    fn member_subscription_becomes_lazy_request() {
        let cmd = json!({ "op": 37, "d": { "subscriptions": { "g1": {
            "typing": true, "activities": true, "threads": true,
            "channels": { "c1": [[0, 99]] }
        }}}});
        let out = outgoing(cmd).unwrap();
        assert_eq!(out["op"], 14);
        let g = &out["d"]["subscriptions"]["g1"];
        assert_eq!(g["active"], true);
        assert_eq!(g["member_list_channels"]["c1"], json!([[0, 99]]));
        assert!(g.get("activities").is_none());
    }

    #[test]
    fn presence_drops_activities_and_unknown_ops_are_not_sent() {
        let p = outgoing(json!({ "op": 3, "d": { "status": "dnd", "since": 0, "activities": [{"name": "Riscord"}], "afk": false }})).unwrap();
        assert_eq!(
            p,
            json!({ "op": 3, "d": { "status": "dnd", "afk": false } })
        );
        // Discord の Go Live（18）・通話（13）は Fluxer では別の意味なので送らない
        assert!(outgoing(json!({ "op": 18, "d": {} })).is_none());
        assert!(outgoing(json!({ "op": 13, "d": {} })).is_none());
        assert!(outgoing(json!({ "op": 4, "d": { "channel_id": null } })).is_some());
    }

    #[test]
    fn ready_is_filled_from_users() {
        let mut d = json!({
            "user": { "id": "1" },
            "users": [{ "id": "2", "username": "friend" }, { "id": "3", "username": "dm" }],
            "relationships": [{ "id": "2", "type": 1 }],
            "private_channels": [{ "id": "c", "type": 1, "recipients": [{ "id": "3" }] }],
            "guilds": [{ "id": "g", "properties": { "owner_id": "1" }, "members": [{ "user": { "id": "1" }, "roles": ["r"] }] }],
            "read_states": [{ "id": "c", "last_message_id": "9", "mention_count": 0 }],
            "user_guild_settings": [{ "guild_id": "g", "channel_overrides": { "c9": { "muted": true } } }],
            "presences": [{ "user": { "id": "2" }, "status": "online", "mobile": true, "custom_status": { "text": "hi" } }]
        });
        incoming("READY", &mut d);
        assert_eq!(d["relationships"][0]["user"]["username"], "friend");
        assert_eq!(d["private_channels"][0]["recipients"][0]["username"], "dm");
        assert_eq!(d["read_state"]["entries"][0]["id"], "c");
        assert_eq!(
            d["user_guild_settings"][0]["channel_overrides"]["c9"]["channel_id"],
            "c9"
        );
        let p = &d["presences"][0];
        assert_eq!(p["activities"][0]["type"], 4);
        assert_eq!(p["activities"][0]["state"], "hi");
        assert_eq!(p["client_status"]["mobile"], "online");
        // 自分の user は ID しか無いのでそのまま（本体は /users/@me から取る）
        assert_eq!(d["guilds"][0]["members"][0]["user"]["id"], "1");
    }

    #[test]
    fn member_list_presence_gets_user_and_activities() {
        let mut d = json!({ "guild_id": "g", "id": "c", "groups": [], "ops": [{ "op": "SYNC", "range": [0, 99], "items": [
            { "group": { "id": "online", "count": 1 } },
            { "member": { "user": { "id": "5", "username": "x" }, "roles": [], "presence": { "status": "idle", "custom_status": null } } }
        ]}]});
        incoming("GUILD_MEMBER_LIST_UPDATE", &mut d);
        let p = &d["ops"][0]["items"][1]["member"]["presence"];
        assert_eq!(p["user"]["id"], "5");
        assert_eq!(p["activities"], json!([]));
        assert_eq!(p["client_status"]["desktop"], "idle");
    }
}
