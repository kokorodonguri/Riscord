//! 同じアカウントの Gateway を 1 本だけにする。同じプロファイルの二重起動は profile.rs が防ぐが、
//! 別のプロファイルに同じアカウントを入れたときは、ここで待たせる。
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};

/// 空いたかを確かめる間隔（ファイルのロックを試すだけで、通信はしない）
const POLL: Duration = Duration::from_secs(1);

/// 持っている間、ほかの Riscord は同じアカウントでつながない。
/// None はロックを使えない環境（読み取り専用など）で、そのときは止めずにつなぐ
#[derive(Debug)]
pub struct Alone(#[allow(dead_code)] Option<std::fs::File>);

/// もうほかで使われていれば None
fn try_hold(dir: &Path, user_id: &str) -> Option<Alone> {
    let name: String = Sha256::digest(user_id.as_bytes())[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let open = || {
        std::fs::create_dir_all(dir)?;
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(name))
    };
    let file = match open() {
        Ok(file) => file,
        Err(e) => {
            eprintln!("接続の lock を作れませんでした: {e}");
            return Some(Alone(None));
        }
    };
    match file.try_lock() {
        Ok(()) => Some(Alone(Some(file))),
        Err(std::fs::TryLockError::WouldBlock) => None,
        Err(std::fs::TryLockError::Error(e)) => {
            eprintln!("接続の lock を取れませんでした: {e}");
            Some(Alone(None))
        }
    }
}

/// 自分だけになるまで待つ。待つことになったら on_wait を 1 度だけ呼ぶ
pub async fn wait(dir: &Path, user_id: &str, on_wait: impl Fn()) -> Alone {
    let mut tries = 0u32;
    loop {
        if let Some(alone) = try_hold(dir, user_id) {
            return alone;
        }
        tries += 1;
        // ログインし直した直後は、前の接続の片付け（最長 2 秒）を待っているだけのことがある
        if tries == 4 {
            on_wait();
        }
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_same_account_waits_until_the_other_window_closes() {
        let dir = std::env::temp_dir().join(format!("riscord-lone-{}", std::process::id()));
        let first = try_hold(&dir, "123").unwrap();
        assert!(try_hold(&dir, "123").is_none());
        assert!(try_hold(&dir, "456").is_some(), "別のアカウントは待たない");
        let told = std::cell::Cell::new(0);
        {
            let waiting = wait(&dir, "123", || told.set(told.get() + 1));
            tokio::pin!(waiting);
            assert!(tokio::time::timeout(Duration::from_secs(60), &mut waiting)
                .await
                .is_err());
            drop(first);
            waiting.await;
        }
        assert_eq!(told.get(), 1);
        // ファイル名から ID は分からない
        for f in std::fs::read_dir(&dir).unwrap() {
            assert!(!f.unwrap().file_name().to_string_lossy().contains("123"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
