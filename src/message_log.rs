//! 削除・編集されたメッセージの記録。同梱プラグイン MessageLogger が有効なときだけ使う。
//! 記録は設定フォルダの message-log.json に残し、再起動後も削除済み・編集前の本文を表示する
use crate::model::{LogMark, Message, PastEdit};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// 削除・編集に備えて覚えておく、最近受け取ったメッセージの数（開いていないチャンネルの分も含む）
const CACHE_MAX: usize = 10_000;
/// 残す記録の数（削除・編集それぞれ）
const LOG_MAX: usize = 3_000;
/// 1つのメッセージに残す編集前の本文の数
const EDITS_MAX: usize = 50;
/// 変更から保存までの間隔（続けて届いても書き込みは1回にまとめる）
const SAVE_DELAY: Duration = Duration::from_secs(3);

#[derive(Clone, Serialize, Deserialize)]
pub struct Deleted {
    pub message: Message,
    /// 削除を受け取った時刻（RFC 3339）
    pub at: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Edited {
    /// 最新の本文のメッセージ
    pub message: Message,
    /// 編集前の本文（古い順）
    pub history: Vec<PastEdit>,
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    /// 記録したアカウントのユーザー ID（古い記録には無い）
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    deleted: Vec<Deleted>,
    #[serde(default)]
    edited: Vec<Edited>,
}

/// 記録するかどうかの条件（プラグインのページで切り替える）
#[derive(Clone, Copy, Default)]
pub struct Options {
    pub ignore_self: bool,
    pub ignore_bots: bool,
}

#[derive(Default)]
pub struct MessageLog {
    pub deleted: HashMap<String, Deleted>,
    pub edited: HashMap<String, Edited>,
    cache: HashMap<String, Message>,
    order: VecDeque<String>,
    loaded: bool,
    dirty_since: Option<Instant>,
    /// 保存に続けて失敗した回数と、次に試してよい時刻（失敗したら間を空けて試し直す）
    save_failures: u32,
    retry_at: Option<Instant>,
    /// 記録が変わるたびに増える（一覧画面の描き直し用）
    pub revision: u64,
    /// 記録を置くファイル（アカウントのフォルダの message-log.json）。空なら保存しない
    pub path: PathBuf,
    /// 記録しているアカウントのユーザー ID。別のアカウントでログインし直したら記録を捨てる
    owner: Option<String>,
    /// 裏で書いた結果。失敗したら true になり、次の save_if_due で変更ありに戻して試し直す
    background_failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// 裏で書く仕事。1 本のスレッドで順に書くので、古い内容が新しい内容を上書きしない
enum WriteJob {
    Write {
        path: PathBuf,
        bytes: Vec<u8>,
        failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    /// それまでの書き込みが終わったら知らせる
    Barrier(std::sync::mpsc::SyncSender<()>),
}

fn writer() -> &'static std::sync::Mutex<std::sync::mpsc::Sender<WriteJob>> {
    static W: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<WriteJob>>> =
        std::sync::OnceLock::new();
    W.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<WriteJob>();
        std::thread::Builder::new()
            .name("message-log".into())
            .spawn(move || {
                for job in rx {
                    match job {
                        WriteJob::Write {
                            path,
                            bytes,
                            failed,
                        } => {
                            if let Err(e) = write_atomic(&path, &bytes) {
                                eprintln!("メッセージの記録を保存できませんでした: {e}");
                                failed.store(true, std::sync::atomic::Ordering::Release);
                            }
                        }
                        WriteJob::Barrier(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .expect("message-log writer");
        std::sync::Mutex::new(tx)
    })
}

/// 裏の書き込みが終わるのを待つ（同期で書く・消す前に。順番が入れ替わらないように）
fn wait_background_writes() {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    if writer().lock().unwrap().send(WriteJob::Barrier(tx)).is_ok() {
        let _ = rx.recv();
    }
}

/// 一時ファイルに書いてディスクまで書き切ってから置き換える（書きかけや電源断で前の記録を壊さない）
fn write_atomic(p: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = p.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.set_len(0)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, p)?;
    crate::cache::sync_parent(p);
    Ok(())
}

pub fn path_for(profile: Option<&str>) -> PathBuf {
    crate::profile::account_dir(profile).join("message-log.json")
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Discord の ID（数字の文字列）を数として比べる
pub fn snowflake_cmp(a: &str, b: &str) -> Ordering {
    (a.len(), a).cmp(&(b.len(), b))
}

impl MessageLog {
    /// ログアウト時にメモリとディスクの記録を破棄する。
    pub fn discard(&mut self) -> std::io::Result<()> {
        // 裏で書きかけの記録が、消したあとに戻ってこないように
        wait_background_writes();
        let path = self.path.clone();
        self.dirty_since = None;
        *self = Self::default();
        self.path = path.clone();
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        for file in [path.clone(), path.with_extension("json.tmp")] {
            match std::fs::remove_file(file) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    /// 初めて使うときにファイルから読む
    pub fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        #[cfg(unix)]
        if let Ok(file) = std::fs::File::open(&self.path) {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
                eprintln!("メッセージの記録の権限を変更できませんでした: {e}");
            }
        }
        let Ok(bytes) = std::fs::read(&self.path) else {
            return;
        };
        let stored = match serde_json::from_slice::<Stored>(&bytes) {
            Ok(stored) => stored,
            Err(e) => {
                // 読めない記録は、次の保存で上書きして失わないよう別の名前で残す
                eprintln!("メッセージの記録を読めませんでした（{e}）。.corrupt として残します");
                let _ = std::fs::rename(&self.path, self.path.with_extension("json.corrupt"));
                return;
            }
        };
        // 別のアカウントの記録は読まない（次に保存するとき今のアカウントの記録で上書きされる）
        if let (Some(me), Some(owner)) = (&self.owner, &stored.owner) {
            if me != owner {
                return;
            }
        }
        if self.owner.is_none() {
            self.owner = stored.owner;
        }
        self.deleted = stored
            .deleted
            .into_iter()
            .map(|d| (d.message.id.clone(), d))
            .collect();
        self.edited = stored
            .edited
            .into_iter()
            .map(|e| (e.message.id.clone(), e))
            .collect();
        self.revision = self.revision.wrapping_add(1);
    }

    /// ログインしたアカウントを伝える。前と違うアカウントなら、前のアカウントの記録と覚えた本文を捨てる
    pub fn set_owner(&mut self, user_id: &str) {
        match self.owner.as_deref() {
            Some(id) if id == user_id => (),
            Some(_) => {
                self.deleted.clear();
                self.edited.clear();
                self.cache.clear();
                self.order.clear();
                self.owner = Some(user_id.to_string());
                self.revision = self.revision.wrapping_add(1);
                if self.loaded {
                    // 前のアカウントの記録がファイルに残らないよう書き直す
                    self.dirty_since.get_or_insert_with(Instant::now);
                }
            }
            None => {
                self.owner = Some(user_id.to_string());
                // 持ち主の無い古い記録に持ち主を書き足す
                if self.loaded && !(self.deleted.is_empty() && self.edited.is_empty()) {
                    self.dirty_since.get_or_insert_with(Instant::now);
                }
            }
        }
    }

    /// 受け取ったメッセージを覚える（後で削除・編集されたときに本文が分かるように）
    pub fn remember(&mut self, m: &Message) {
        if let Some(old) = self.cache.get_mut(&m.id) {
            *old = m.clone();
            old.log = None;
            return;
        }
        let mut copy = m.clone();
        copy.log = None;
        self.cache.insert(m.id.clone(), copy);
        self.order.push_back(m.id.clone());
        while self.order.len() > CACHE_MAX {
            if let Some(id) = self.order.pop_front() {
                self.cache.remove(&id);
            }
        }
    }

    pub fn cached(&self, id: &str) -> Option<&Message> {
        self.cache.get(id)
    }

    pub fn wanted(m: &Message, me: Option<&str>, opt: Options) -> bool {
        !(opt.ignore_self && me == Some(m.author.id.as_str()))
            && !(opt.ignore_bots && m.author.bot)
            && !m.is_call()
    }

    /// 削除を記録する
    pub fn on_delete(&mut self, m: &Message) {
        self.ensure_loaded();
        let mut message = m.clone();
        message.log = None;
        self.deleted
            .insert(m.id.clone(), Deleted { message, at: now() });
        self.cache.remove(&m.id);
        trim(&mut self.deleted, |d| d.at.clone());
        self.changed();
    }

    /// 編集を記録する（old は編集前のメッセージ）
    pub fn on_edit(&mut self, old: &Message, new_content: &str) {
        self.ensure_loaded();
        let entry = self.edited.entry(old.id.clone()).or_insert_with(|| {
            let mut message = old.clone();
            message.log = None;
            Edited {
                message,
                history: Vec::new(),
            }
        });
        entry.history.push(PastEdit {
            content: old.content.clone(),
            at: now(),
        });
        if entry.history.len() > EDITS_MAX {
            entry.history.remove(0);
        }
        entry.message.content = new_content.to_string();
        if let Some(c) = self.cache.get_mut(&old.id) {
            c.content = new_content.to_string();
        }
        trim(&mut self.edited, |e| {
            e.history.last().map(|h| h.at.clone()).unwrap_or_default()
        });
        self.changed();
    }

    /// このメッセージに付ける印（記録が無ければ None）
    pub fn mark_for(&self, id: &str) -> Option<Box<LogMark>> {
        let deleted_at = self.deleted.get(id).map(|d| d.at.clone());
        let edits = self
            .edited
            .get(id)
            .map(|e| e.history.clone())
            .unwrap_or_default();
        (deleted_at.is_some() || !edits.is_empty()).then(|| Box::new(LogMark { deleted_at, edits }))
    }

    /// 読み込んだ一覧に印を付け、記録にある削除済みメッセージを元の位置へ戻す。
    /// from_start が false なら、一覧の先頭より新しいものだけ戻す（それより前はまだ読んでいない）
    pub fn restore(&mut self, channel: &str, list: &mut Vec<Message>, from_start: bool) {
        self.ensure_loaded();
        for m in list.iter_mut() {
            m.log = self.mark_for(&m.id);
        }
        let first = list.first().map(|m| m.id.clone());
        let have: HashSet<&str> = list.iter().map(|m| m.id.as_str()).collect();
        let extra: Vec<Message> = self
            .deleted
            .values()
            .filter(|d| d.message.channel_id == channel && !have.contains(d.message.id.as_str()))
            .filter(|d| {
                from_start
                    || first
                        .as_deref()
                        .is_some_and(|f| snowflake_cmp(&d.message.id, f).is_ge())
            })
            .map(|d| {
                let mut m = d.message.clone();
                m.log = self.mark_for(&m.id);
                m
            })
            .collect();
        if extra.is_empty() {
            return;
        }
        list.extend(extra);
        list.sort_by(|a, b| snowflake_cmp(&a.id, &b.id));
    }

    pub fn clear(&mut self) {
        self.ensure_loaded();
        self.deleted.clear();
        self.edited.clear();
        self.changed();
    }

    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.dirty_since.get_or_insert_with(Instant::now);
    }

    /// 変更から少し経っていれば保存する。次に保存すべきまでの時間を返す
    pub fn save_if_due(&mut self) -> Option<Duration> {
        if self
            .background_failed
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            // 裏の書き込みに失敗した: 変更ありに戻して、間を空けて試し直す
            self.dirty_since.get_or_insert_with(Instant::now);
            self.save_failed();
        }
        let since = self.dirty_since?;
        let elapsed = since.elapsed();
        if elapsed < SAVE_DELAY {
            return Some(SAVE_DELAY - elapsed);
        }
        if let Some(at) = self.retry_at {
            let now = Instant::now();
            if now < at {
                return Some(at - now);
            }
        }
        self.flush_in_background();
        None
    }

    /// 書き出しを裏のスレッドに任せる（UI スレッドでファイルを書いて fsync を待たない）。
    /// 失敗は background_failed で知らされ、次の save_if_due で試し直す
    fn flush_in_background(&mut self) {
        let Some(bytes) = self.serialize() else {
            self.save_failed();
            return;
        };
        if self.path.as_os_str().is_empty() {
            self.dirty_since = None;
            return;
        }
        let job = WriteJob::Write {
            path: self.path.clone(),
            bytes,
            failed: self.background_failed.clone(),
        };
        if writer().lock().unwrap().send(job).is_ok() {
            self.dirty_since = None;
            self.save_failures = 0;
            self.retry_at = None;
        } else {
            self.save_failed();
        }
    }

    fn serialize(&self) -> Option<Vec<u8>> {
        let stored = Stored {
            owner: self.owner.clone(),
            deleted: self.deleted.values().cloned().collect(),
            edited: self.edited.values().cloned().collect(),
        };
        serde_json::to_vec(&stored).ok()
    }

    /// 変更があればこの場で書き出す（終了時など）。書けなかったら変更ありのまま残して false（間を空けて試し直す）
    pub fn flush(&mut self) -> bool {
        if self.dirty_since.is_none() {
            return true;
        }
        let Some(bytes) = self.serialize() else {
            return self.save_failed();
        };
        if self.path.as_os_str().is_empty() {
            // 保存先がない（保存しない設定）。変更は残さない
            self.dirty_since = None;
            return true;
        }
        // 裏で書きかけの古い内容が、あとからこの内容を上書きしないように
        wait_background_writes();
        match write_atomic(&self.path, &bytes) {
            Ok(()) => {
                self.dirty_since = None;
                self.save_failures = 0;
                self.retry_at = None;
                true
            }
            Err(e) => {
                eprintln!("メッセージの記録を保存できませんでした: {e}");
                self.save_failed()
            }
        }
    }

    /// 保存に失敗した。変更ありのまま、3 秒・6 秒…と間を延ばして（最長 1 分）試し直す
    fn save_failed(&mut self) -> bool {
        self.save_failures = self.save_failures.saturating_add(1);
        let wait = (SAVE_DELAY * 2u32.saturating_pow(self.save_failures - 1).min(20))
            .min(Duration::from_secs(60));
        self.retry_at = Some(Instant::now() + wait);
        false
    }
}

impl Drop for MessageLog {
    fn drop(&mut self) {
        self.flush();
    }
}

/// 上限を超えたら古い記録から捨てる
fn trim<T>(map: &mut HashMap<String, T>, at: impl Fn(&T) -> String) {
    if map.len() <= LOG_MAX {
        return;
    }
    let mut v: Vec<(String, String)> = map.iter().map(|(k, x)| (at(x), k.clone())).collect();
    v.sort();
    for (_, k) in v.into_iter().take(map.len() - LOG_MAX) {
        map.remove(&k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, content: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": id, "channel_id": "c", "author": { "id": "u", "username": "u" },
            "content": content, "timestamp": "2026-01-01T00:00:00+00:00",
        }))
        .unwrap()
    }

    fn log() -> MessageLog {
        let mut l = MessageLog::default();
        l.loaded = true;
        l
    }

    #[test]
    fn deleted_message_is_restored_in_order() {
        let mut l = log();
        l.on_delete(&msg("15", "消えた"));
        l.on_delete(&msg("5", "まだ読んでいない所"));
        let mut list = vec![msg("10", "a"), msg("20", "b")];
        l.restore("c", &mut list, false);
        let ids: Vec<_> = list.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["10", "15", "20"]);
        assert!(list[1].log.as_ref().unwrap().deleted_at.is_some());
        l.restore("c", &mut list, true);
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].id, "5");
        l.dirty_since = None;
    }

    #[test]
    fn edits_are_kept_oldest_first() {
        let mut l = log();
        let m = msg("1", "最初");
        l.on_edit(&m, "二回目");
        let mut m2 = m.clone();
        m2.content = "二回目".into();
        l.on_edit(&m2, "三回目");
        let mark = l.mark_for("1").unwrap();
        let old: Vec<_> = mark.edits.iter().map(|e| e.content.as_str()).collect();
        assert_eq!(old, ["最初", "二回目"]);
        assert_eq!(l.edited["1"].message.content, "三回目");
        l.dirty_since = None;
    }

    /// 書き込みに失敗しても変更ありのまま残し、間を空けて試し直す。書けたら変更なしになる
    #[test]
    fn failed_save_keeps_changes_and_retries() {
        let dir = std::env::temp_dir().join(format!("riscord-log-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 親が「ファイル」なので書けない
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let mut l = log();
        l.path = blocker.join("message-log.json");
        l.on_delete(&msg("1", "消された"));
        assert!(!l.flush());
        assert!(l.dirty_since.is_some());
        // すぐには試し直さない
        assert!(l.save_if_due().is_some_and(|d| d > Duration::ZERO));
        l.path = dir.join("message-log.json");
        assert!(l.flush());
        assert!(l.dirty_since.is_none());
        assert!(l.path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snowflakes_compare_numerically() {
        assert_eq!(snowflake_cmp("9", "10"), Ordering::Less);
        assert_eq!(snowflake_cmp("100", "99"), Ordering::Greater);
    }

    #[cfg(unix)]
    #[test]
    fn saved_log_restricts_existing_temporary_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("riscord-log-permissions-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("message-log.json");
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, "old").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut log = log();
        log.path = path.clone();
        log.on_delete(&msg("1", "private"));
        log.flush();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn discard_removes_pending_and_saved_records() {
        let dir = std::env::temp_dir().join(format!("riscord-log-discard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("message-log.json");
        let mut log = log();
        log.path = path.clone();
        log.on_delete(&msg("1", "private"));
        log.flush();
        log.on_delete(&msg("2", "pending"));
        log.discard().unwrap();
        assert!(!path.exists());
        assert!(log.deleted.is_empty());
        drop(log);
        assert!(!path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 別のアカウントでログインし直したら、前のアカウントの記録を出さない（ファイルからも読まない）
    #[test]
    fn other_account_does_not_see_previous_log() {
        let dir = std::env::temp_dir().join(format!("riscord-log-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("message-log.json");
        let mut a = log();
        a.path = path.clone();
        a.set_owner("A");
        a.remember(&msg("9", "覚えた本文"));
        a.on_delete(&msg("1", "A の DM"));
        a.flush();
        // 同じ記録のまま B でログイン
        a.set_owner("B");
        assert!(a.deleted.is_empty() && a.cached("9").is_none());
        a.dirty_since = None;
        // 起動し直して B でログインしてから読んでも、A の記録は出ない
        let mut b = MessageLog::default();
        b.path = path.clone();
        b.set_owner("B");
        b.ensure_loaded();
        assert!(b.deleted.is_empty());
        // A なら読める
        let mut a2 = MessageLog::default();
        a2.path = path.clone();
        a2.set_owner("A");
        a2.ensure_loaded();
        assert!(a2.deleted.contains_key("1"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
