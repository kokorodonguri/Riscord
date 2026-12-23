//! Discord との通信の記録。アカウントを制限されたとき、直前に何を送っていたかを後から確かめるためのもの。
//! この PC にだけ保存する。トークン・本文・検索語・招待コード・ID は書かない。
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const FILE_NAME: &str = "request-log.txt";
/// ファイルに残す最大の行数。超えたら古いものから捨てて KEEP_LINES にする
const MAX_LINES: usize = 2000;
const KEEP_LINES: usize = 1500;

#[derive(Default)]
struct Pending {
    lines: Vec<String>,
    /// ファイルの行数（まだ数えていなければ None）
    written: Option<usize>,
}

/// path が None なら何も記録しない（テスト用）
#[derive(Default)]
pub struct RequestLog {
    path: Option<PathBuf>,
    pending: Mutex<Pending>,
}

impl RequestLog {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            pending: Default::default(),
        }
    }

    /// method と、ID を伏せたパス（guard::mask_path）と結果
    pub fn rest(&self, method: &reqwest::Method, path: &str, result: &str) {
        if self.path.is_some() {
            self.note(&format!(
                "{method} {} {result}",
                super::guard::mask_path(path)
            ));
        }
    }

    pub fn note(&self, text: &str) {
        if self.path.is_none() {
            return;
        }
        let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f %z");
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        p.lines.push(format!("{at} {text}\n"));
        // 書けない状態が続いてもメモリに溜め続けない
        if p.lines.len() > MAX_LINES {
            p.lines.drain(..MAX_LINES - KEEP_LINES);
        }
    }

    /// 溜めた分をファイルに書く
    pub fn flush(&self) {
        let Some(path) = &self.path else { return };
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if p.lines.is_empty() {
            return;
        }
        match write(path, &p.lines, p.written) {
            Ok(n) => {
                p.lines.clear();
                p.written = Some(n);
            }
            Err(e) => eprintln!("通信の記録を保存できませんでした: {e}"),
        }
    }
}

fn write(path: &Path, lines: &[String], written: Option<usize>) -> std::io::Result<usize> {
    let count = |p: &Path| std::fs::read(p).map(|b| b.iter().filter(|b| **b == b'\n').count());
    let old = match written {
        Some(n) => n,
        None => count(path).unwrap_or(0),
    };
    let total = old + lines.len();
    if total <= MAX_LINES {
        let mut opts = std::fs::OpenOptions::new();
        opts.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(path)?.write_all(lines.concat().as_bytes())?;
        return Ok(total);
    }
    let mut text = String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned();
    text.push_str(&lines.concat());
    let all: Vec<&str> = text.split_inclusive('\n').collect();
    let kept = &all[all.len().saturating_sub(KEEP_LINES)..];
    let tmp = path.with_extension("tmp");
    crate::cache::write_private(&tmp, kept.concat().as_bytes())?;
    std::fs::rename(&tmp, path)?;
    Ok(kept.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_is_private_masked_and_bounded() {
        let dir = std::env::temp_dir().join(format!("riscord-reqlog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        let _ = std::fs::remove_file(&path);
        let log = RequestLog::new(path.clone());
        log.rest(
            &reqwest::Method::GET,
            "/guilds/123456/messages/search?content=himitsu",
            "200",
        );
        log.rest(&reqwest::Method::POST, "/invites/kokorocode", "400 captcha");
        log.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("GET /guilds/:id/messages/search 200"));
        for secret in ["123456", "himitsu", "kokorocode"] {
            assert!(!text.contains(secret));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        for i in 0..MAX_LINES {
            log.note(&format!("n{i}"));
            if i % 100 == 0 {
                log.flush();
            }
        }
        log.flush();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.lines().count() <= MAX_LINES);
        assert!(text.ends_with(&format!("n{}\n", MAX_LINES - 1)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
