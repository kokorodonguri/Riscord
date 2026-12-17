//! 描画1回にかかった UI スレッドの時間（組み立て・配置・描き込み。GPU の処理は含まない）を数える。
//! RISCORD_FRAME_STATS を付けて起動したときだけ、10 秒ごとに回数と分布を標準エラーへ出す
use std::cell::RefCell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const REPORT_EVERY: Duration = Duration::from_secs(10);

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RISCORD_FRAME_STATS").is_some_and(|v| !v.is_empty()))
}

struct Stats {
    since: Instant,
    frames: Vec<Duration>,
}

thread_local! {
    static STATS: RefCell<Option<Stats>> = const { RefCell::new(None) };
}

pub fn record(took: Duration) {
    STATS.with(|s| {
        let mut s = s.borrow_mut();
        let s = s.get_or_insert_with(|| Stats {
            since: Instant::now(),
            frames: Vec::new(),
        });
        s.frames.push(took);
        let elapsed = s.since.elapsed();
        if elapsed < REPORT_EVERY {
            return;
        }
        let mut v = std::mem::take(&mut s.frames);
        s.since = Instant::now();
        v.sort_unstable();
        let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize].as_secs_f64() * 1e3;
        let total: Duration = v.iter().sum();
        eprintln!(
            "[frame] {:.1}s frames={} fps={:.2} busy={:.2}% mean={:.2}ms p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms",
            elapsed.as_secs_f64(),
            v.len(),
            v.len() as f64 / elapsed.as_secs_f64(),
            total.as_secs_f64() / elapsed.as_secs_f64() * 100.0,
            total.as_secs_f64() * 1e3 / v.len() as f64,
            at(0.5),
            at(0.95),
            at(0.99),
            at(1.0),
        );
    });
}
