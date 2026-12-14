//! すぐに開くための手元の控え。前回の自分・サーバー・DM・チャンネル・最近の会話を保存しておき、
//! 次の起動ではログインの完了を待たずにそれを表示する（ログインは裏で進み、届いたものから入れ替わる）。
//! トークンを保存しているときだけ書く。中身は会話なので、トークンと同じく本人だけが読めるようにする。
//! 別のアカウントの控えを出さないよう、トークンのハッシュが一致するときだけ使う
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::model::{Channel, Guild, Message, Role, User};

/// 形式を変えたら上げる（古い控えは読まずに捨てる）
pub const VERSION: u32 = 2;
/// 1チャンネルに残す件数
pub const MESSAGES_PER_CHANNEL: usize = 50;
/// 会話を残すチャンネル数（最近開いた順）
pub const CHANNELS: usize = 10;

#[derive(Serialize, Deserialize, Default)]
pub struct Snapshot {
    pub version: u32,
    /// 控えの持ち主（ユーザー ID）。トークンが変わっても同じアカウントなら使う
    pub owner: String,
    pub me: Option<User>,
    pub guilds: Vec<Guild>,
    pub dms: Vec<Channel>,
    /// (サーバー ID, チャンネル一覧)
    pub channels: Vec<(String, Vec<Channel>)>,
    pub roles: Vec<(String, Vec<Role>)>,
    /// (チャンネル ID, 古い順のメッセージ)。古く開いたチャンネルから並ぶ
    pub messages: Vec<(String, Vec<Message>)>,
    pub sel_guild: Option<String>,
    pub sel_channel: Option<String>,
}

pub fn path(profile: Option<&str>) -> PathBuf {
    crate::profile::cache_dir(profile).join("snapshot.json")
}

/// 画像の控えを置くフォルダ
pub fn image_dir() -> PathBuf {
    crate::app::cache_root().join("riscord").join("images")
}

/// トークンの持ち主のユーザー ID。Discord のトークンは最初の「.」までがユーザー ID の base64 なので、
/// 通信せずに分かる。読めないトークンでは控えを使わない
pub fn token_owner(token: &str) -> Option<String> {
    use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
    use base64::Engine as _;
    let head = token.trim().split('.').next()?.trim_end_matches('=');
    let bytes = STANDARD_NO_PAD
        .decode(head)
        .or_else(|_| URL_SAFE_NO_PAD.decode(head))
        .ok()?;
    let id = String::from_utf8(bytes).ok()?;
    (!id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

/// そのプロファイルのトークンの持ち主。Discord のトークンはそれ自体から分かる。
/// Fluxer のトークン（flx_…）には ID が入っていないので、ログインしたときに覚えた組（remember_owner）を見る
pub fn owner_for(profile: Option<&str>, token: &str) -> Option<String> {
    token_owner(token).or_else(|| remembered_owner(profile, token))
}

fn owner_path(profile: Option<&str>) -> PathBuf {
    crate::profile::account_dir(profile).join("owner")
}

/// トークンそのものは書かず、ハッシュと持ち主の ID の組だけを書く
fn token_hash(token: &str) -> String {
    use sha2::Digest as _;
    hex(&sha2::Sha256::digest(token.trim().as_bytes()))
}

/// このトークンの持ち主を覚える（次の起動で控えを出すため）
pub fn remember_owner(profile: Option<&str>, token: &str, user_id: &str) {
    if user_id.is_empty() || !user_id.bytes().all(|b| b.is_ascii_digit()) {
        return;
    }
    let p = owner_path(profile);
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    if let Err(e) = std::fs::write(&p, format!("{} {user_id}", token_hash(token))) {
        eprintln!("アカウントの持ち主を記録できませんでした: {e}");
    }
}

/// ログアウトしたら持ち主の記録も消す
pub fn forget_owner(profile: Option<&str>) {
    let _ = std::fs::remove_file(owner_path(profile));
}

fn remembered_owner(profile: Option<&str>, token: &str) -> Option<String> {
    let text = std::fs::read_to_string(owner_path(profile)).ok()?;
    let (hash, id) = text.trim().split_once(' ')?;
    (hash == token_hash(token) && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        .then(|| id.to_string())
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// このトークンの控えがあれば返す
pub fn load(profile: Option<&str>, token: &str) -> Option<Snapshot> {
    let bytes = std::fs::read(path(profile)).ok()?;
    let s: Snapshot = match serde_json::from_slice(&bytes) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("起動用の控えを読めませんでした: {e}");
            return None;
        }
    };
    let owner = owner_for(profile, token)?;
    (s.version == VERSION && s.owner == owner && s.me.as_ref().is_some_and(|m| m.id == owner))
        .then_some(s)
}

/// 同時に2つ書いて壊さないように
static WRITE: Mutex<()> = Mutex::new(());
static GENERATIONS: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, u64>>> =
    std::sync::OnceLock::new();

pub fn generation(profile: Option<&str>) -> u64 {
    *GENERATIONS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(&path(profile))
        .unwrap_or(&0)
}

/// 控えを書く順番の番号。作った順に取り、書くときにこれより新しい番号を書いていたら捨てる
/// （裏のスレッドがロックを取る順は決まらないので、古い控えが新しい控えを上書きしないように）
static WRITE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static WRITTEN_SEQ: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, u64>>> =
    std::sync::OnceLock::new();

/// 控えを作ったときに取る番号
pub fn next_write_seq() -> u64 {
    WRITE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub fn write_if_current(
    profile: Option<&str>,
    bytes: &[u8],
    generation: u64,
    seq: u64,
) -> std::io::Result<()> {
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    if self::generation(profile) != generation {
        return Ok(());
    }
    let mut written = WRITTEN_SEQ.get_or_init(Default::default).lock().unwrap();
    let last = written.entry(path(profile)).or_insert(0);
    if *last > seq {
        return Ok(());
    }
    *last = seq;
    drop(written);
    write_unlocked(profile, bytes)
}

/// 一時ファイルに書いてから置き換える（途中で落ちても前の控えが残る）
#[cfg(test)]
pub fn write(profile: Option<&str>, bytes: &[u8]) -> std::io::Result<()> {
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    write_unlocked(profile, bytes)
}

fn write_unlocked(profile: Option<&str>, bytes: &[u8]) -> std::io::Result<()> {
    let p = path(profile);
    std::fs::create_dir_all(p.parent().unwrap())?;
    let tmp = p.with_extension("json.tmp");
    write_private(&tmp, bytes)?;
    std::fs::rename(&tmp, &p)?;
    sync_parent(&p);
    Ok(())
}

/// 本人だけが読めるファイルとして書き、ディスクまで書き切る（このあと rename で置き換える前提。
/// 書き切らずに置き換えると、電源断で中身が空のファイルが残ることがある）
pub fn write_private(p: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    write_private_file(p, bytes)?.sync_all()
}

/// write_private のディスクまで書き切らない版（壊れても取り直せるアイコンの控えなど）
pub fn write_private_unsynced(p: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    write_private_file(p, bytes).map(drop)
}

/// rename した結果（ディレクトリの中身）もディスクに書き切る。できなくても気にしない
pub fn sync_parent(p: &std::path::Path) {
    #[cfg(unix)]
    if let Some(dir) = p.parent() {
        let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    }
    #[cfg(not(unix))]
    let _ = p;
}

fn write_private_file(p: &std::path::Path, bytes: &[u8]) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(p)?;
    f.write_all(bytes)?;
    Ok(f)
}

/// ログアウト・ログイン失敗のとき。会話の控えを残さない
pub fn remove(profile: Option<&str>) {
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let p = path(profile);
    let mut generations = GENERATIONS.get_or_init(Default::default).lock().unwrap();
    let generation = generations.entry(p.clone()).or_default();
    *generation = generation.wrapping_add(1);
    let _ = std::fs::remove_file(p);
}

/// アイコンの控えがこれより多くなったら、古いものから捨てる
const MAX_IMAGES: usize = 3000;
const KEEP_IMAGES: usize = 2000;

/// 前に間引いてから 1 時間たっていれば、裏で画像の控えを間引く（起動したままでも上限を超えて増え続けないように）
pub fn prune_images_if_due() {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    match *last {
        // 起動時は呼び出し元が別に間引いている
        None => *last = Some(now),
        Some(at) if now.duration_since(at) >= std::time::Duration::from_secs(3600) => {
            *last = Some(now);
            std::thread::spawn(prune_images);
        }
        Some(_) => {}
    }
}

/// アイコンの控えを上限まで減らす（起動時に裏で1回）
pub fn prune_images() {
    let Ok(dir) = std::fs::read_dir(image_dir()) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = dir
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= MAX_IMAGES {
        return;
    }
    files.sort();
    for (_, p) in &files[..files.len() - KEEP_IMAGES] {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod generation_tests {
    use super::*;

    #[test]
    fn removal_invalidates_queued_writes() {
        let profile = Some("cache-generation-test");
        let old = generation(profile);
        write_if_current(profile, b"old", old, next_write_seq()).unwrap();
        remove(profile);
        write_if_current(profile, b"stale", old, next_write_seq()).unwrap();
        assert!(!path(profile).exists());
        write_if_current(profile, b"new", generation(profile), next_write_seq()).unwrap();
        assert_eq!(std::fs::read(path(profile)).unwrap(), b"new");
        // あとから届いた古い番号の控えでは上書きしない
        let older = next_write_seq();
        let newer = next_write_seq();
        write_if_current(profile, b"newest", generation(profile), newer).unwrap();
        write_if_current(profile, b"older", generation(profile), older).unwrap();
        assert_eq!(std::fs::read(path(profile)).unwrap(), b"newest");
        remove(profile);
    }
}
