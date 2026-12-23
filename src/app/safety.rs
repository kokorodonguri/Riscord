//! スパムと見なされやすい操作を短い間に繰り返したら知らせる（操作は止めない）
use super::*;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RiskyAction {
    Send,
    Join,
    Friend,
    NewDm,
}

impl RiskyAction {
    /// 知らせる目安（この長さの間に、この回数）。Discord は基準を公開していないので、控えめに決めた値
    fn limit(self) -> (Duration, usize) {
        const TEN_MINUTES: Duration = Duration::from_secs(600);
        match self {
            Self::Send => (Duration::from_secs(10), 8),
            Self::Join => (TEN_MINUTES, 3),
            Self::Friend => (TEN_MINUTES, 5),
            Self::NewDm => (TEN_MINUTES, 5),
        }
    }
}

/// 同じ種類の警告を出し直すまでの間隔
const WARN_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Safety(HashMap<RiskyAction, (VecDeque<Instant>, Option<Instant>)>);

impl Safety {
    /// count 回の操作を数える。知らせるべきなら true
    fn record(&mut self, action: RiskyAction, count: usize, now: Instant) -> bool {
        let (window, limit) = action.limit();
        let (times, warned) = self.0.entry(action).or_default();
        while times
            .front()
            .is_some_and(|t| now.duration_since(*t) >= window)
        {
            times.pop_front();
        }
        times.extend(std::iter::repeat_n(now, count.min(limit)));
        while times.len() > limit {
            times.pop_front();
        }
        if times.len() < limit || warned.is_some_and(|t| now.duration_since(t) < WARN_INTERVAL) {
            return false;
        }
        *warned = Some(now);
        true
    }
}

impl App {
    /// 危ない操作を count 回した。続けすぎていれば知らせる
    pub(super) fn note_risky(&mut self, action: RiskyAction, count: usize) {
        if self.service.is_fluxer() || !self.safety.record(action, count, Instant::now()) {
            return;
        }
        let text = match action {
            RiskyAction::Send => tr!(
                "短い間に続けて送信しています。Discord にスパムと見なされるおそれがあるので、少し間を空けてください",
                "You're sending messages quickly. Discord may treat this as spam, so please slow down",
                "你在短时间内连续发送消息。Discord 可能会将其视为垃圾信息，请放慢速度"
            ),
            RiskyAction::Join => tr!(
                "短い間に続けてサーバーに参加しています。アカウントを制限されるおそれがあるので、時間を空けてください",
                "You're joining servers quickly. Your account may be restricted, so please wait a while",
                "你在短时间内连续加入服务器。账号可能会受到限制，请稍后再试"
            ),
            RiskyAction::Friend => tr!(
                "短い間に続けてフレンド申請をしています。アカウントを制限されるおそれがあるので、時間を空けてください",
                "You're sending friend requests quickly. Your account may be restricted, so please wait a while",
                "你在短时间内连续发送好友请求。账号可能会受到限制，请稍后再试"
            ),
            RiskyAction::NewDm => tr!(
                "短い間に続けて新しい相手との DM を開いています。アカウントを制限されるおそれがあるので、時間を空けてください",
                "You're opening DMs with new people quickly. Your account may be restricted, so please wait a while",
                "你在短时间内连续与新用户开启私信。账号可能会受到限制，请稍后再试"
            ),
        };
        if action == RiskyAction::Send {
            self.set_compose_notice(text.to_string());
        } else {
            self.show_toast(text);
        }
    }

    /// DM の横に出すプロフィールを取りに行ってよいか。
    /// DM を次々に切り替えたときに続けて取らないよう、しばらく開いたままのときだけ true
    pub fn dm_profile_due(&mut self, user_id: &str) -> bool {
        self.dm_profile_due_at(user_id, Instant::now())
    }

    fn dm_profile_due_at(&mut self, user_id: &str, now: Instant) -> bool {
        const DWELL: Duration = Duration::from_secs(1);
        let since = match &self.dm_profile_wait {
            Some((id, since)) if id == user_id => *since,
            _ => {
                self.dm_profile_wait = Some((user_id.to_owned(), now));
                now
            }
        };
        let elapsed = now.duration_since(since);
        if elapsed < DWELL {
            self.repaint_after(DWELL - elapsed);
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_at_the_limit_and_not_again_for_a_minute() {
        let mut s = Safety::default();
        let now = Instant::now();
        let at = |secs| now + Duration::from_secs(secs);
        for _ in 0..7 {
            assert!(!s.record(RiskyAction::Send, 1, now));
        }
        assert!(s.record(RiskyAction::Send, 1, now));
        assert!(!s.record(RiskyAction::Send, 8, at(5)));
        assert!(s.record(RiskyAction::Send, 8, at(61)));
        // 種類ごとに別に数える
        assert!(!s.record(RiskyAction::Join, 1, now));
    }

    #[test]
    fn slow_actions_never_warn_and_split_messages_count_each_part() {
        let mut s = Safety::default();
        let now = Instant::now();
        for i in 0..50 {
            assert!(!s.record(RiskyAction::Send, 1, now + Duration::from_secs(i * 2)));
        }
        assert!(Safety::default().record(RiskyAction::Send, 9, now));
    }

    #[test]
    fn dm_profile_waits_until_the_dm_stays_open() {
        let mut app = App::default();
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        assert!(!app.dm_profile_due_at("a", now));
        assert!(!app.dm_profile_due_at("b", at(500)));
        assert!(!app.dm_profile_due_at("a", at(1000)));
        assert!(!app.dm_profile_due_at("a", at(1900)));
        assert!(app.dm_profile_due_at("a", at(2000)));
    }
}
