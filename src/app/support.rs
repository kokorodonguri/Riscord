//! Riscord のサポートサーバー。Discord で初めてログインしたときに一度だけ参加するか聞き、
//! 設定の「バージョン」からも参加できる。勝手には参加させない（押されたときだけ招待を受ける）

use super::*;

/// サポートサーバーの招待コード（期限なし）
pub const SUPPORT_INVITE: &str = "QqtCf39hkH";

#[derive(Default)]
pub struct Support {
    /// この起動で、もう招待を調べ始めた
    checked: bool,
    /// 招待を調べている要求（GetInvite）
    lookup: Option<u64>,
    /// 参加している要求（AcceptInvite）
    join: Option<u64>,
    /// 参加するか聞いているサーバーの名前（Some のあいだ確認を出す）
    pub prompt: Option<String>,
}

impl App {
    /// サーバー一覧が届いたとき。まだ聞いていなければ招待を調べる（Discord だけ・起動ごとに一度）
    pub(super) fn support_check(&mut self) {
        if cfg!(test)
            || crate::demo::enabled()
            || self.service.is_fluxer()
            || self.settings.support_asked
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
            // 調べられなかったら、次に起動したときにまた調べる
            let Ok(v) = result else { return };
            let gid = v["guild"]["id"].as_str().unwrap_or_default();
            if self.guilds.iter().any(|g| g.id == gid) {
                // もう入っている
                self.support_answered();
            } else {
                let name = v["guild"]["name"].as_str().unwrap_or("Riscord").to_owned();
                self.support.prompt = Some(name);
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
                self.show_toast(tr!(
                    "ここでは参加できませんでした。開いたブラウザから参加してください",
                    "Couldn't join here. Please join from the browser that opened",
                    "无法在此加入。请在打开的浏览器中加入"
                ));
            }
        }
    }

    /// 「参加する」（確認から・設定から）
    pub fn support_join(&mut self) {
        self.support_answered();
        if self.support.join.is_none() {
            self.support.join = Some(self.api(net::ApiCall::AcceptInvite(SUPPORT_INVITE.into())));
        }
    }

    /// 「参加しない」
    pub fn support_decline(&mut self) {
        self.support_answered();
    }

    /// 答えたので、このアカウントではもう聞かない
    fn support_answered(&mut self) {
        self.support.prompt = None;
        if !self.settings.support_asked {
            self.settings.support_asked = true;
            self.save_settings();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invite(gid: &str) -> serde_json::Value {
        serde_json::json!({ "code": SUPPORT_INVITE, "guild": { "id": gid, "name": "Riscord" } })
    }

    #[test]
    fn asks_only_when_not_a_member() {
        let mut app = App::default();
        app.support.lookup = Some(1);
        app.support_result(1, Ok(invite("42")));
        assert_eq!(app.support.prompt.as_deref(), Some("Riscord"));
        assert!(!app.settings.support_asked);

        app.support_decline();
        assert!(app.support.prompt.is_none());
        assert!(app.settings.support_asked);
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
        assert!(app.settings.support_asked);
    }

    #[test]
    fn failed_lookup_asks_again_next_launch() {
        let mut app = App::default();
        app.support.lookup = Some(1);
        app.support_result(1, Err("GET /invites/x: 500".into()));
        assert!(app.support.prompt.is_none());
        assert!(!app.settings.support_asked);
    }
}
