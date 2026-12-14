//! Configurable, monthly rotating, pseudonymous device counts.
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::sync::{Condvar, Mutex, Once};
use std::time::Duration;

const ENDPOINT: &str = "https://monitor.dongurihub.com/riscord-usage/v1/ping";
static ENABLED: Mutex<bool> = Mutex::new(false);
static CHANGED: Condvar = Condvar::new();
static START: Once = Once::new();

pub fn set_enabled(enabled: bool) {
    *ENABLED.lock().unwrap() = enabled;
    CHANGED.notify_all();
    if enabled {
        START.call_once(|| {
            std::thread::spawn(|| {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                loop {
                    let mut enabled = ENABLED.lock().unwrap();
                    while !*enabled {
                        enabled = CHANGED.wait(enabled).unwrap();
                    }
                    drop(enabled);
                    runtime.block_on(send());
                    let enabled = ENABLED.lock().unwrap();
                    let _ = CHANGED.wait_timeout(enabled, Duration::from_secs(60 * 60));
                }
            });
        });
    }
}

async fn send() {
    let Some(secret) = device_secret() else {
        return;
    };
    let month = chrono::Utc::now().format("%Y-%m").to_string();
    let mut hash = Sha256::new();
    hash.update(b"riscord-usage-v1\0");
    hash.update(secret);
    hash.update(month.as_bytes());
    let id = format!("{:x}", hash.finalize());
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return;
    };
    let _ = client
        .post(ENDPOINT)
        .json(&serde_json::json!({"id": id, "month": month}))
        .send()
        .await;
}

fn device_secret() -> Option<Vec<u8>> {
    use std::io::Write;
    let path = crate::profile::shared_dir().join("usage-secret");
    if let Ok(secret) = std::fs::read(&path) {
        return (secret.len() == 32).then_some(secret);
    }
    std::fs::create_dir_all(path.parent()?).ok()?;
    let mut secret = [0u8; 32];
    rand::rngs::OsRng.try_fill_bytes(&mut secret).ok()?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut f) => {
            f.write_all(&secret).ok()?;
            Some(secret.to_vec())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::read(path).ok().filter(|s| s.len() == 32)
        }
        Err(_) => None,
    }
}
