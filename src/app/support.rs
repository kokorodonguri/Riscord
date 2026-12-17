//! Riscord のサポートサーバー。Discord でログインするたび、まだ入っていなければ参加するか聞く
//! （「もう表示しない」を選ぶまで）。設定の「バージョン」からも参加できる。
//! 勝手には参加させない（押されたときだけ招待を受ける）

use super::*;

/// サポートサーバーの招待コード（期限なし）
pub const SUPPORT_INVITE: &str = "xyxtfAXXdZ";
/// サポートサーバーの ID。招待コードを更新するときも参加済みかを判定する。
pub const SUPPORT_GUILD_ID: &str = "1582015616720568412";

#[derive(Default)]
pub struct JoinServer {
    pub open: bool,
    pub input: String,
    pub request: Option<u64>,
    pub error: bool,
    pub failed_code: Option<String>,
    pub error_detail: Option<String>,
}

/// Accept only codes or links belonging to the current service/instance.
fn invite_code(service: &crate::service::Service, input: &str) -> Option<String> {
    let input = input.trim();
    let code = if input.contains("://") {
        let url = reqwest::Url::parse(input).ok()?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        let bases: Vec<String> = match service {
            crate::service::Service::Discord => vec![
                "https://discord.gg".into(),
                "https://discord.com/invite".into(),
                "https://discordapp.com/invite".into(),
            ],
            crate::service::Service::Fluxer(e) => vec![
                e.invite.clone(),
                format!("{}/invite", e.webapp.trim_end_matches('/')),
            ],
        };
        bases
            .into_iter()
            .filter_map(|s| reqwest::Url::parse(&s).ok())
            .find_map(|base| {
                if base.scheme() != "https" || base.origin() != url.origin() {
                    return None;
                }
                let prefix = format!("{}/", base.path().trim_end_matches('/'));
                url.path().strip_prefix(&prefix).map(str::to_owned)
            })?
    } else {
        input.to_owned()
    };
    (!code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(code)
}

impl App {
    pub fn submit_join_server(&mut self) {
        if self.join_server.request.is_some() {
            return;
        }
        let Some(code) = invite_code(&self.service, &self.join_server.input) else {
            self.join_server.error = true;
            self.join_server.failed_code = None;
            return;
        };
        if !self.service.is_fluxer()
            && code == SUPPORT_INVITE
            && self.guilds.iter().any(|g| g.id == SUPPORT_GUILD_ID)
        {
            self.join_server = JoinServer::default();
            self.pick_guild(Some(SUPPORT_GUILD_ID.into()));
            return;
        }
        self.join_server.error = false;
        self.join_server.error_detail = None;
        self.join_server.failed_code = Some(code.clone());
        self.join_server.request = Some(self.api(net::ApiCall::AcceptInvite(code)));
    }

    pub(super) fn join_server_result(&mut self, result: Result<serde_json::Value, String>) {
        self.join_server.request = None;
        if let Err(reason) = result {
            self.join_server.error = true;
            self.join_server.error_detail = Some(reason);
        } else {
            self.join_server = JoinServer::default();
            self.show_toast(tr!(
                "サーバーに参加しました",
                "Joined the server",
                "已加入服务器"
            ));
        }
    }
}

#[derive(Default)]
pub struct Support {
    /// このログインで、もう招待を調べ始めた
    checked: bool,
    /// 招待を調べている要求（GetInvite）
    lookup: Option<u64>,
    /// 参加している要求（AcceptInvite）
    join: Option<u64>,
    /// 参加するか聞いているサーバーの名前（Some のあいだ確認を出す）
    pub prompt: Option<String>,
    /// 確認の「もう表示しない」にチェックが入っている
    pub dont_show_again: bool,
}

impl Support {
    /// ログインし直したとき。次にサーバー一覧が届いたらまた調べる
    pub fn reset_check(&mut self) {
        self.checked = false;
    }
}

impl App {
    /// サーバー一覧が届いたとき。「もう表示しない」でなければ招待を調べる（Discord だけ・ログインごとに一度）
    pub(super) fn support_check(&mut self) {
        if cfg!(test)
            || crate::demo::enabled()
            || self.service.is_fluxer()
            || self.settings.support_prompt_dismissed
            || self.support.checked
        {
            return;
        }
        self.support.checked = true;
        self.support.lookup = Some(self.api(net::ApiCall::GetInvite(SUPPORT_INVITE.into())));
    }

    pub(super) fn is_support_request(&self, id: u64) -> bool {
        self.support.lookup == Some(id) || self.support.join == Some(id)
    }

    pub(super) fn support_result(&mut self, id: u64, result: Result<serde_json::Value, String>) {
        if self.support.lookup == Some(id) {
            self.support.lookup = None;
            // 調べられなかったら聞かない（次にログインしたときにまた調べる）
            let v = match result {
                Ok(v) => v,
                Err(e) => {
                    // 招待が無効になっていると案内が誰にも出なくなるので、気づけるように残す
                    eprintln!("サポートサーバーの招待を調べられませんでした: {e}");
                    return;
                }
            };
            let Some(gid) = v["guild"]["id"].as_str() else {
                return;
            };
            // もう入っていれば聞かない
            if !self.guilds.iter().any(|g| g.id == gid) {
                let name = v["guild"]["name"].as_str().unwrap_or("Riscord").to_owned();
                self.support.prompt = Some(name);
                self.support.dont_show_again = false;
            }
            return;
        }
        self.support.join = None;
        match result {
            Ok(_) => self.show_toast(tr!(
                "サポートサーバーに参加しました",
                "Joined the support server",
                "已加入支持服务器"
            )),
            Err(e) => {
                // CAPTCHA を求められたときなど。ブラウザで招待を開いて、そこで参加してもらう
                eprintln!("サポートサーバーに参加できませんでした: {e}");
                open_url(&self.service.invite_url(SUPPORT_INVITE));
                self.info_dialog = Some((
                    tr!(
                        "サーバーに参加できませんでした",
                        "Couldn't join the server",
                        "无法加入服务器"
                    )
                    .into(),
                    format!(
                        "{}\n\n{}",
                        e,
                        tr!(
                            "招待リンクをブラウザーで開きました。",
                            "The invite was opened in your browser.",
                            "邀请链接已在浏览器中打开。"
                        )
                    ),
                ));
            }
        }
    }

    /// 「参加する」（確認から・設定から）。参加できなくても、次のログインで未参加ならまた聞く
    pub fn support_join(&mut self) {
        self.support.prompt = None;
        if self.guilds.iter().any(|g| g.id == SUPPORT_GUILD_ID) {
            self.settings_open = false;
            self.pick_guild(Some(SUPPORT_GUILD_ID.into()));
            return;
        }
        if self.support.join.is_none() {
            self.support.join = Some(self.api(net::ApiCall::AcceptInvite(SUPPORT_INVITE.into())));
        }
    }

    /// 「参加しない」。「もう表示しない」にチェックがあるときだけ、二度と聞かない
    pub fn support_decline(&mut self) {
        self.support.prompt = None;
        if self.support.dont_show_again && !self.settings.support_prompt_dismissed {
            self.settings.support_prompt_dismissed = true;
            self.save_settings();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_links_are_bound_to_the_selected_service() {
        let discord = crate::service::Service::Discord;
        assert_eq!(
            invite_code(&discord, " https://discord.gg/Ab-c_1?x=1 ").as_deref(),
            Some("Ab-c_1")
        );
        assert_eq!(
            invite_code(&discord, "https://discord.com/invite/abc").as_deref(),
            Some("abc")
        );
        assert_eq!(invite_code(&discord, "abc").as_deref(), Some("abc"));
        for invalid in [
            "",
            "https://discord.gg.evil.test/abc",
            "https://discord.gg/a/b",
            "http://discord.gg/abc",
            "https://fluxer.gg/abc",
        ] {
            assert!(invite_code(&discord, invalid).is_none(), "{invalid}");
        }
        let fluxer = crate::service::Service::Fluxer(crate::service::Endpoints {
            instance: "example.test".into(),
            api: "https://example.test/api".into(),
            gateway: "wss://example.test".into(),
            media: "https://example.test".into(),
            static_cdn: String::new(),
            webapp: "https://example.test/app".into(),
            invite: "https://invite.example.test/join".into(),
            sso: None,
        });
        assert_eq!(
            invite_code(&fluxer, "https://invite.example.test/join/abc").as_deref(),
            Some("abc")
        );
        assert_eq!(
            invite_code(&fluxer, "https://example.test/app/invite/abc").as_deref(),
            Some("abc")
        );
        assert!(invite_code(&fluxer, "https://discord.gg/abc").is_none());
    }

    fn invite(gid: &str) -> serde_json::Value {
        serde_json::json!({ "code": SUPPORT_INVITE, "guild": { "id": gid, "name": "Riscord" } })
    }

    #[test]
    fn decline_without_checkbox_asks_again() {
        let mut app = App::default();
        app.support.lookup = Some(1);
        app.support_result(1, Ok(invite("42")));
        assert_eq!(app.support.prompt.as_deref(), Some("Riscord"));
        assert!(!app.support.dont_show_again);

        app.support_decline();
        assert!(app.support.prompt.is_none());
        assert!(!app.settings.support_prompt_dismissed);

        // 次のログインでまた聞く
        app.support.reset_check();
        app.support.lookup = Some(2);
        app.support_result(2, Ok(invite("42")));
        assert_eq!(app.support.prompt.as_deref(), Some("Riscord"));
    }

    #[test]
    fn decline_with_checkbox_stops_asking() {
        let mut app = App::default();
        app.support.lookup = Some(1);
        app.support_result(1, Ok(invite("42")));
        app.support.dont_show_again = true;
        app.support_decline();
        assert!(app.support.prompt.is_none());
        assert!(app.settings.support_prompt_dismissed);
    }

    #[test]
    fn join_does_not_dismiss() {
        let mut app = App::default();
        app.support.lookup = Some(1);
        app.support_result(1, Ok(invite("42")));
        app.support.dont_show_again = true;
        app.support_join();
        assert!(app.support.prompt.is_none());
        assert!(!app.settings.support_prompt_dismissed);
    }

    #[test]
    fn members_are_not_asked() {
        let mut app = App::default();
        app.guilds.push(
            serde_json::from_value(serde_json::json!({ "id": "42", "name": "Riscord" })).unwrap(),
        );
        app.support.lookup = Some(1);
        app.support_result(1, Ok(invite("42")));
        assert!(app.support.prompt.is_none());
        assert!(!app.settings.support_prompt_dismissed);
    }

    #[test]
    fn opening_support_when_already_joined_does_not_accept_invite_again() {
        let mut app = App::default();
        app.guilds.push(
            serde_json::from_value(serde_json::json!({
                "id": SUPPORT_GUILD_ID, "name": "Riscord support server"
            }))
            .unwrap(),
        );
        app.settings_open = true;
        app.support_join();
        assert_eq!(app.sel_guild.as_deref(), Some(SUPPORT_GUILD_ID));
        assert!(!app.settings_open);
        assert!(app.support.join.is_none());
    }

    #[test]
    fn failed_lookup_does_not_ask() {
        let mut app = App::default();
        app.support.lookup = Some(1);
        app.support_result(1, Err("GET /invites/x: 500".into()));
        assert!(app.support.prompt.is_none());
        assert!(!app.settings.support_prompt_dismissed);
    }

    #[test]
    fn old_support_asked_flag_is_ignored() {
        let s: Settings = serde_json::from_str(r#"{ "support_asked": true }"#).unwrap();
        assert!(!s.support_prompt_dismissed);
    }
}
