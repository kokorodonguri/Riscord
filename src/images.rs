//! 画像の取得とデコード。http(s):// は接続を使い回す reqwest のクライアント1つで取り、file:// はファイルを読む。
//! デコード（GIF・アニメーション WebP の全フレームを含む）は UI スレッドの外で行い、
//! 終わるまでは読み込み中として扱う。大きすぎるものは縮小・フレームの間引きをしてメモリも抑える。
//! 出来上がった画像は gpui の RenderImage（BGRA）で持ち、`img()` にそのまま渡せる（アニメも gpui が進める）
use gpui::RenderImage;
use image::{
    codecs::gif::GifDecoder, codecs::webp::WebPDecoder, AnimationDecoder as _, Delay, Frame,
    ImageDecoder as _, RgbaImage,
};
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::wake::Waker;

/// 1フレームの最大画素数。表示は最大 640×480、縦長なら 324×720 ほど（高DPI で倍）なので、
/// これより大きいものは縮める
const MAX_FRAME_PIXELS: u32 = 1280 * 800;
/// 背景画像（file://）はウィンドウいっぱいに敷くので大きめまで許す
const MAX_BACKGROUND_PIXELS: u32 = 3840 * 2160;
/// 1枚のアニメーションに使うメモリの上限。超えるならフレームを間引く
const MAX_BYTES: usize = 64 * 1024 * 1024;
/// 同時にデコードする数。UI と通信のために 2 コアを残し、残りを 1〜4 本まで使う。
/// 実測（480×270・30 フレームの GIF 24 枚）: 1 本 286ms、2 本 137ms、4 本 77ms。
/// 2 コア機では 1 本にして描画を詰まらせず、多コア機では画像の多いチャンネルを早く出す。
/// 4 本より増やすと、大きなアニメの一時メモリ（1 枚最大 MAX_BYTES）が重なるので止める
fn decoders() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(2).clamp(1, 4))
}
const MAX_DOWNLOAD_BYTES: usize = 16 * 1024 * 1024;
const DOWNLOADS: usize = 4;
const MAX_CACHE_ENTRIES: usize = 256;
const MAX_CACHE_BYTES: usize = 256 * 1024 * 1024;
const RETRY_DELAY: Duration = Duration::from_secs(30);
const RATE_LIMITED_DELAY: Duration = Duration::from_secs(10 * 60);

#[derive(Clone)]
pub enum Img {
    Ready(Arc<RenderImage>),
    Pending,
    Failed,
}

enum Entry {
    Pending(Arc<()>, bool),
    Ready(Arc<RenderImage>),
    /// 次に読み直してよい時刻（None なら読み直さない）と、続けて失敗した回数
    Failed(Option<Instant>, u32),
}

/// 次に読み直すまでの時間。消えた画像・期限切れの URL など、断られたものは読み直さない
fn retry_delay(error: &str, failures: u32) -> Option<Duration> {
    match error.parse::<u16>() {
        Ok(408) => {}
        Ok(429) => return Some(RATE_LIMITED_DELAY * failures.min(6)),
        Ok(400..=499) => return None,
        _ => {}
    }
    Some(RETRY_DELAY * (1 << (failures - 1).min(6)))
}

// 同じ URI を捨てて再取得した場合、古い非同期処理は新しい要求を完了できない。
fn is_current_request(entry: Option<&Entry>, request: &Arc<()>) -> bool {
    matches!(entry, Some(Entry::Pending(current, _)) if Arc::ptr_eq(current, request))
}

fn image_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .filter_map(|i| image.as_bytes(i))
        .map(<[u8]>::len)
        .sum()
}

/// 画像の控え。最後に使った順は「使った番号」で持つ（毎フレームの get で並びを作り直さない）。
/// 読み込み済みの画像の合計バイト数も数えておき、読み込みのたびに全件を数え直さない
#[derive(Default)]
struct Cache {
    map: HashMap<String, Slot>,
    tick: u64,
    bytes: usize,
    /// 直前の描画が始まったときの番号。これより後に使ったものは画面に出ているので捨てない。
    /// 分割表示では区画ごとに描画が始まるので、1つ前の区切りまでさかのぼって守る
    shown_since: u64,
    frame_start: u64,
}

struct Slot {
    entry: Entry,
    used: u64,
}

impl Cache {
    fn get(&self, key: &str) -> Option<&Entry> {
        self.map.get(key).map(|s| &s.entry)
    }

    #[cfg(test)]
    fn contains_key(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    /// 使った印を付ける（無ければ何もしない）
    fn touch(&mut self, key: &str) {
        self.tick += 1;
        if let Some(s) = self.map.get_mut(key) {
            s.used = self.tick;
        }
    }

    /// 入れる（同じ鍵の古いものは捨てる）。使った印も新しくする
    fn insert(&mut self, key: String, entry: Entry) -> Option<Arc<RenderImage>> {
        self.tick += 1;
        if let Entry::Ready(i) = &entry {
            self.bytes += image_bytes(i);
        }
        let old = self.map.insert(
            key,
            Slot {
                entry,
                used: self.tick,
            },
        );
        old.and_then(|s| self.released(s.entry))
    }

    /// 捨てる。読み込み済みの画像なら返す（GPU のテクスチャを解放してもらう）
    fn remove(&mut self, key: &str) -> Option<Arc<RenderImage>> {
        let s = self.map.remove(key)?;
        self.released(s.entry)
    }

    fn released(&mut self, entry: Entry) -> Option<Arc<RenderImage>> {
        match entry {
            Entry::Ready(i) => {
                self.bytes = self.bytes.saturating_sub(image_bytes(&i));
                Some(i)
            }
            _ => None,
        }
    }

    /// 描画の始まりの印。evict はこれより前に使ったものだけを捨てる
    fn begin_frame(&mut self) {
        self.shown_since = self.frame_start;
        self.frame_start = self.tick;
    }

    /// 件数・バイト数が上限に収まるまで、keep と画面に出ているもの以外を古い順に捨てる。
    /// 画面に出ているものだけで上限を超えるときは、一時的に超えたままにする
    /// （捨てるとすぐ同じ描画で取り直しになり、読み込みが止まらなくなる）。
    /// 上限を超えるのは新しく入れたときだけなので、そのときだけ一番古いものを探す
    fn evict(&mut self, keep: &str, dropped: &mut Vec<Arc<RenderImage>>) {
        while self.map.len() > MAX_CACHE_ENTRIES
            || (self.bytes > MAX_CACHE_BYTES && self.map.len() > 1)
        {
            let shown_since = self.shown_since;
            let Some(oldest) = self
                .map
                .iter()
                .filter(|(k, s)| k.as_str() != keep && s.used <= shown_since)
                .min_by_key(|(_, s)| s.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(i) = self.remove(&oldest) {
                dropped.push(i);
            }
        }
    }
}

struct Store {
    cache: Mutex<Cache>,
    /// 捨てた画像。描画側で GPU のテクスチャも解放する
    dropped: Mutex<Vec<Arc<RenderImage>>>,
    waker: Mutex<Waker>,
    rt: tokio::runtime::Runtime,
    http: reqwest::Client,
    decode: Arc<tokio::sync::Semaphore>,
    downloads: tokio::sync::Semaphore,
    priority_downloads: tokio::sync::Semaphore,
}

fn store() -> &'static Store {
    static S: OnceLock<Store> = OnceLock::new();
    S.get_or_init(|| Store {
        cache: Mutex::new(Cache::default()),
        dropped: Mutex::new(Vec::new()),
        waker: Mutex::new(Waker::default()),
        // 待ち時間がほとんどなので少数のスレッドで足りる
        rt: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("image")
            .enable_all()
            .build()
            .expect("tokio"),
        http: image_client(Duration::from_secs(30)).expect("http client"),
        decode: Arc::new(tokio::sync::Semaphore::new(decoders())),
        downloads: tokio::sync::Semaphore::new(DOWNLOADS),
        priority_downloads: tokio::sync::Semaphore::new(2),
    })
}

fn image_client(read_timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(crate::login::USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(read_timeout)
        .build()
}

/// 読み込みが終わったときに画面を描き直してもらう口
pub fn set_waker(w: Waker) {
    *store().waker.lock().unwrap() = w;
}

/// 画像を返す。まだなら読み込みを始めて Pending
pub fn get(uri: &str) -> Img {
    get_variant(uri, false, false)
}

/// Prioritize message author avatars over other image downloads.
pub fn get_priority(uri: &str) -> Img {
    get_variant(uri, false, true)
}

/// Full-screen images use a separate, higher-resolution cache entry.
pub fn get_preview(uri: &str) -> Img {
    get_variant(uri, true, false)
}

fn preview_key(uri: &str) -> String {
    format!("preview:{uri}")
}

fn get_variant(uri: &str, preview: bool, priority: bool) -> Img {
    let s = store();
    let preview_key_buf;
    let key: &str = if preview {
        preview_key_buf = preview_key(uri);
        &preview_key_buf
    } else {
        uri
    };
    let mut cache = s.cache.lock().unwrap();
    // 読み込み済み・読み込み中なら印を付けて返すだけ（文字列の確保も並べ替えもしない）
    cache.touch(key);
    let mut failures = 0;
    match cache.get(key) {
        Some(Entry::Ready(i)) => return Img::Ready(i.clone()),
        Some(Entry::Pending(_, was_priority)) if !priority || *was_priority => return Img::Pending,
        Some(Entry::Pending(_, _)) => {}
        Some(Entry::Failed(at, _)) if at.is_none_or(|t| t > Instant::now()) => return Img::Failed,
        Some(Entry::Failed(_, n)) => failures = *n,
        None => {}
    }
    let key = key.to_string();
    let request = Arc::new(());
    let mut dropped = Vec::new();
    dropped.extend(cache.insert(key.clone(), Entry::Pending(request.clone(), priority)));
    cache.evict(&key, &mut dropped);
    drop(cache);
    if !dropped.is_empty() {
        s.dropped.lock().unwrap().append(&mut dropped);
    }
    let uri = uri.to_string();
    s.rt.spawn(async move {
        let s = store();
        let semaphore = if priority {
            &s.priority_downloads
        } else {
            &s.downloads
        };
        let Ok(_download_permit) = semaphore.acquire().await else {
            return;
        };
        // キューで待っている間に破棄された要求は通信を開始しない。
        if !is_current_request(s.cache.lock().unwrap().get(&key), &request) {
            return;
        }
        let max = if preview || uri.starts_with("file://") {
            MAX_BACKGROUND_PIXELS
        } else {
            MAX_FRAME_PIXELS
        };
        let disk = disk_path(&uri);
        let result = 'load: {
            // ディスクの控えが読めなければ（途中で切れた・壊れた）消して取り直す
            if let Some(p) = &disk {
                if let Some(b) = read_disk_cache(p).await {
                    match decode_current(&key, &request, b, max).await {
                        None => return,
                        Some((_, Ok(frames))) => break 'load Ok(frames),
                        Some((_, Err(e))) => {
                            eprintln!("画像の控えが壊れていたので取り直します {uri}: {e}");
                            let _ = tokio::fs::remove_file(p).await;
                        }
                    }
                }
            }
            let b = match load_bytes(&s.http, &uri).await {
                Ok(b) => b,
                Err(e) => break 'load Err(e),
            };
            match decode_current(&key, &request, b, max).await {
                None => return,
                Some((b, Ok(frames))) => {
                    // 画像として読めたものだけ控える（ログイン画面の HTML などを残さない）
                    if let Some(p) = disk {
                        let _ = tokio::task::spawn_blocking(move || save_disk_cache(&p, &b)).await;
                    }
                    Ok(frames)
                }
                Some((_, Err(e))) => Err(e),
            }
        };
        let mut cache = s.cache.lock().unwrap();
        if !is_current_request(cache.get(&key), &request) {
            return;
        }
        match result {
            Ok(frames) => {
                let mut dropped = Vec::new();
                dropped.extend(cache.insert(
                    key.clone(),
                    Entry::Ready(Arc::new(RenderImage::new(frames))),
                ));
                cache.evict(&key, &mut dropped);
                if !dropped.is_empty() {
                    s.dropped.lock().unwrap().append(&mut dropped);
                }
            }
            Err(e) => {
                eprintln!("画像の読み込み失敗 {uri}: {e}");
                let failures = failures.saturating_add(1);
                let delay = retry_delay(&e, failures);
                cache.insert(
                    key,
                    Entry::Failed(delay.map(|d| Instant::now() + d), failures),
                );
                if let Some(delay) = delay {
                    s.waker.lock().unwrap().wake_after(delay);
                }
            }
        }
        drop(cache);
        s.waker.lock().unwrap().wake();
    });
    Img::Pending
}

/// 読み込み済みなら返す（読み込みは始めない）。テストで結果を待つのに使う
#[cfg(test)]
pub fn peek(uri: &str) -> Img {
    match store().cache.lock().unwrap().get(uri) {
        Some(Entry::Ready(i)) => Img::Ready(i.clone()),
        Some(Entry::Pending(_, _)) => Img::Pending,
        Some(Entry::Failed(..)) => Img::Failed,
        None => Img::Pending,
    }
}

/// キャッシュから捨てる（次に get したら読み直す）
pub fn forget(uri: &str) {
    let s = store();
    let removed = s.cache.lock().unwrap().remove(uri);
    if let Some(i) = removed {
        s.dropped.lock().unwrap().push(i);
    }
}

/// 画像を「使っている」App の数。キャッシュは全体で 1 つなので、分割表示で別のアカウントが
/// 同じ画像を出していても、片方がチャンネルを捨てたときに解放しないよう数える
fn holders() -> &'static Mutex<HashMap<String, usize>> {
    static H: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    H.get_or_init(|| Mutex::new(HashMap::new()))
}

/// App がこの画像を使い始めた（同じ App からは 1 回だけ呼ぶ）
pub fn hold(uri: &str) {
    *holders()
        .lock()
        .unwrap()
        .entry(uri.to_string())
        .or_default() += 1;
}

/// App がこの画像を使わなくなった。どの App も使っていなければキャッシュから捨てる
pub fn unhold(uri: &str) {
    let last = {
        let mut h = holders().lock().unwrap();
        match h.get_mut(uri) {
            Some(n) if *n > 1 => {
                *n -= 1;
                false
            }
            _ => {
                h.remove(uri);
                true
            }
        }
    };
    if last {
        forget(uri);
    }
}

/// 画像を使っている App の数（テスト用）
#[cfg(test)]
#[allow(dead_code)]
pub fn holder_count(uri: &str) -> usize {
    holders().lock().unwrap().get(uri).copied().unwrap_or(0)
}

pub fn forget_preview(uri: &str) {
    forget(&preview_key(uri));
}

/// キャッシュの外で作った画像（スタンプなど）を捨てる。描画側で GPU のテクスチャも解放する
pub fn release(img: Arc<RenderImage>) {
    store().dropped.lock().unwrap().push(img);
}

/// 捨てた画像（GPU のテクスチャを解放するため）
pub fn take_dropped() -> Vec<Arc<RenderImage>> {
    // 描画の頭で呼ばれるので、ここで描画の区切りも付ける
    store().cache.lock().unwrap().begin_frame();
    std::mem::take(&mut *store().dropped.lock().unwrap())
}

#[cfg(test)]
pub(crate) fn release_queued(image: &Arc<RenderImage>) -> bool {
    store()
        .dropped
        .lock()
        .unwrap()
        .iter()
        .any(|item| Arc::ptr_eq(item, image))
}

/// デコード待ちの順番を取ってデコードする。待っている間に捨てられた（チャンネルを閉じた等）なら None。
/// 控えに書くために、中身も返す
async fn decode_current(
    key: &str,
    request: &Arc<()>,
    bytes: Vec<u8>,
    max: u32,
) -> Option<(Vec<u8>, Result<Vec<Frame>, String>)> {
    let s = store();
    let _permit = s.decode.clone().acquire_owned().await;
    if !is_current_request(s.cache.lock().unwrap().get(key), request) {
        return None;
    }
    Some(
        tokio::task::spawn_blocking(move || {
            let r = decode(&bytes, max);
            (bytes, r)
        })
        .await
        .unwrap_or_else(|_| (Vec::new(), Err("decode panicked".into()))),
    )
}

/// ディスクの控えを読む（無い・大きすぎるなら None）
async fn read_disk_cache(p: &std::path::Path) -> Option<Vec<u8>> {
    if !tokio::fs::metadata(p)
        .await
        .is_ok_and(|m| m.len() <= MAX_DOWNLOAD_BYTES as u64)
    {
        return None;
    }
    tokio::fs::read(p)
        .await
        .ok()
        .filter(|b| !b.is_empty() && b.len() <= MAX_DOWNLOAD_BYTES)
}

/// 控えを書く。同じ画像を同時に書いても混ざらないよう、一時ファイルの名前は書くたびに変える
fn save_disk_cache(p: &std::path::Path, bytes: &[u8]) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else {
        return;
    };
    let _ = std::fs::create_dir_all(dir);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(
        "{}.{}.{n}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    if crate::cache::write_private_unsynced(&tmp, bytes).is_ok() && std::fs::rename(&tmp, p).is_ok()
    {
        return;
    }
    let _ = std::fs::remove_file(&tmp);
}

/// 1 枚を取り終えるまでの上限。少しずつ届き続ける応答でも、ここで諦める
const LOAD_TIMEOUT: Duration = Duration::from_secs(60);

async fn load_bytes(http: &reqwest::Client, uri: &str) -> Result<Vec<u8>, String> {
    tokio::time::timeout(LOAD_TIMEOUT, fetch_bytes(http, uri))
        .await
        .unwrap_or_else(|_| {
            Err(tr!(
                "画像の読み込みに時間がかかりすぎました",
                "Loading the image took too long",
                "图片加载时间过长"
            )
            .into())
        })
}

async fn fetch_bytes(http: &reqwest::Client, uri: &str) -> Result<Vec<u8>, String> {
    if let Some(path) = uri.strip_prefix("file://") {
        return tokio::fs::read(path)
            .await
            .map_err(|e| format!("{path}: {e}"));
    }
    if !(uri.starts_with("http://") || uri.starts_with("https://")) {
        return Err(tr!("対応していない URI", "Unsupported URI", "不支持的 URI").into());
    }
    let mut resp = http.get(uri).send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("{}", status.as_u16()));
    }
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_DOWNLOAD_BYTES as u64)
    {
        return Err(tr!(
            "画像のダウンロードサイズが上限を超えました",
            "The image download exceeded the size limit",
            "图片下载大小超出上限"
        )
        .into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if chunk.len() > MAX_DOWNLOAD_BYTES - bytes.len() {
            return Err(tr!(
                "画像のダウンロードサイズが上限を超えました",
                "The image download exceeded the size limit",
                "图片下载大小超出上限"
            )
            .into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// アイコン（ユーザー・サーバー・グループ DM）はディスクにも控え、次の起動ですぐ出す。
/// URL にハッシュが入っていて中身が変わらないので、期限なしで使ってよい
fn disk_path(uri: &str) -> Option<std::path::PathBuf> {
    if !crate::service::Cdn::is_kept_icon(uri) {
        return None;
    }
    use sha2::Digest as _;
    let name = crate::cache::hex(&sha2::Sha256::digest(uri.as_bytes()));
    Some(crate::cache::image_dir().join(name))
}

/// ブラウザと同じく、極端に短い表示時間（0〜10ms）は 100ms とみなす
fn frame_delay(d: Duration) -> Duration {
    if d < Duration::from_millis(20) {
        Duration::from_millis(100)
    } else {
        d
    }
}

fn shrink(img: RgbaImage, max: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if (w as u64) * (h as u64) <= max as u64 {
        return img;
    }
    let k = (max as f64 / (w as f64 * h as f64)).sqrt();
    let (nw, nh) = (
        ((w as f64 * k) as u32).max(1),
        ((h as f64 * k) as u32).max(1),
    );
    image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle)
}

/// RGBA（非乗算）を gpui の BGRA のフレームにする
pub fn bgra_frame(mut img: RgbaImage, delay: Duration) -> Frame {
    for p in img.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    Frame::from_parts(img, 0, 0, Delay::from_saturating_duration(delay))
}

/// RGBA の1枚絵から RenderImage を作る（貼り付けた画像のサムネイルなど）
pub fn render_image(img: RgbaImage) -> Arc<RenderImage> {
    Arc::new(RenderImage::new(vec![bgra_frame(img, Duration::ZERO)]))
}

fn is_gif(b: &[u8]) -> bool {
    b.starts_with(b"GIF8")
}

fn is_webp(b: &[u8]) -> bool {
    b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP"
}

/// Reject images before allocating a full-size decoded canvas.
pub(crate) fn check_decode_dimensions(w: u32, h: u32) -> Result<(), String> {
    const MAX_DECODE_PIXELS: u64 = 16 * 1024 * 1024;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_DECODE_PIXELS {
        return Err("image dimensions exceed decode limit".into());
    }
    Ok(())
}

/// 全フレームをデコードする。メモリの上限を超えそうなら、表示時間を足し合わせながらフレームを間引く
pub fn decode(bytes: &[u8], max_pixels: u32) -> Result<Vec<Frame>, String> {
    let (frames, (w, h)): (image::Frames<'_>, (u32, u32)) = if is_gif(bytes) {
        let d =
            GifDecoder::new(Cursor::new(bytes)).map_err(|e| format!("GIF decode failure ({e})"))?;
        let dims = d.dimensions();
        check_decode_dimensions(dims.0, dims.1)?;
        (d.into_frames(), dims)
    } else if is_webp(bytes) {
        let mut d = WebPDecoder::new(Cursor::new(bytes))
            .map_err(|e| format!("WebP decode failure ({e})"))?;
        let dims = d.dimensions();
        check_decode_dimensions(dims.0, dims.1)?;
        if !d.has_animation() {
            let img = image::DynamicImage::from_decoder(d)
                .map_err(|e| format!("WebP decode failure ({e})"))?
                .to_rgba8();
            return Ok(vec![bgra_frame(shrink(img, max_pixels), Duration::ZERO)]);
        }
        d.set_background_color(image::Rgba([0, 0, 0, 0]))
            .map_err(|e| format!("WebP decode failure ({e})"))?;
        (d.into_frames(), dims)
    } else {
        let reader = image::ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|e| format!("decode failure ({e})"))?;
        let decoder = reader
            .into_decoder()
            .map_err(|e| format!("decode failure ({e})"))?;
        let (w, h) = decoder.dimensions();
        check_decode_dimensions(w, h)?;
        let img = image::DynamicImage::from_decoder(decoder)
            .map_err(|e| format!("decode failure ({e})"))?
            .to_rgba8();
        return Ok(vec![bgra_frame(shrink(img, max_pixels), Duration::ZERO)]);
    };
    let frame_bytes = (w.max(1) as usize * h.max(1) as usize).min(max_pixels as usize) * 4;
    let max_frames = (MAX_BYTES / frame_bytes).max(1);
    let mut images: Vec<RgbaImage> = Vec::new();
    let mut durations: Vec<Duration> = Vec::new();
    // 最初は全部残し、上限に達したら1つおきに減らして間隔を倍にする（総フレーム数を先に知らなくて済む）
    let mut step = 1usize;
    let started = std::time::Instant::now();
    for (i, f) in frames.enumerate() {
        // コマは最後まで全部デコードするので、小さなコマを大量に並べた画像で延々と CPU を使わないよう、
        // コマ数と時間で打ち切る（そこまでのコマでアニメーションする）
        if i >= MAX_DECODED_FRAMES || started.elapsed() > MAX_DECODE_TIME {
            break;
        }
        let f = f.map_err(|e| format!("frame decode failure ({e})"))?;
        let delay = frame_delay(f.delay().into());
        if i % step == 0 {
            images.push(shrink(f.into_buffer(), max_pixels));
            durations.push(delay);
            if images.len() > max_frames {
                let mut j = 0;
                images.retain(|_| {
                    j += 1;
                    j % 2 == 1
                });
                durations = durations.chunks(2).map(|c| c.iter().sum()).collect();
                step *= 2;
            }
        } else if let Some(last) = durations.last_mut() {
            *last += delay;
        }
    }
    if images.is_empty() {
        return Err("no frames".into());
    }
    Ok(images
        .into_iter()
        .zip(durations)
        .map(|(img, d)| bgra_frame(img, d))
        .collect())
}

/// アニメーションでデコードするコマの上限
const MAX_DECODED_FRAMES: usize = 1000;
/// 1 枚のアニメーションのデコードに使う時間の上限
const MAX_DECODE_TIME: Duration = Duration::from_secs(5);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_frame_animation_stops_at_frame_limit() {
        use image::codecs::gif::GifEncoder;
        let mut bytes = Vec::new();
        {
            let mut enc = GifEncoder::new_with_speed(&mut bytes, 30);
            for _ in 0..(MAX_DECODED_FRAMES + 50) {
                let img = RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
                enc.encode_frame(image::Frame::new(img)).unwrap();
            }
        }
        let frames = decode(&bytes, MAX_FRAME_PIXELS).unwrap();
        assert!(!frames.is_empty());
        assert!(frames.len() <= MAX_DECODED_FRAMES);
    }

    #[test]
    fn rejects_oversized_gif_canvas_before_decoding() {
        let gif = b"GIF89a\xff\xff\xff\xff\x00\x00\x00;";
        assert!(decode(gif, MAX_FRAME_PIXELS).is_err());
    }

    #[test]
    fn preview_uses_separate_cache_and_is_removed_on_close() {
        let uri = "https://example.invalid/preview-cache-test.png";
        let request = Arc::new(());
        let mut cache = store().cache.lock().unwrap();
        cache.insert(uri.into(), Entry::Pending(request.clone(), false));
        cache.insert(preview_key(uri), Entry::Pending(request, false));
        drop(cache);

        forget_preview(uri);
        let mut cache = store().cache.lock().unwrap();
        assert!(cache.contains_key(uri));
        assert!(!cache.contains_key(&preview_key(uri)));
        cache.remove(uri);
    }

    #[test]
    fn preview_pixel_budget_preserves_more_detail_than_thumbnail() {
        let original = RgbaImage::new(1600, 1200);
        let thumbnail = shrink(original.clone(), MAX_FRAME_PIXELS);
        let preview = shrink(original, MAX_BACKGROUND_PIXELS);
        assert!(thumbnail.width() < preview.width());
        assert_eq!(preview.dimensions(), (1600, 1200));
    }

    /// 同時デコード数ごとの所要時間（GIF の多いチャンネルを開いたときの代わり）。
    /// `cargo test --release bench_decode_concurrency -- --ignored --nocapture`
    #[test]
    #[ignore = "manual performance measurement"]
    fn bench_decode_concurrency() {
        let bytes = Arc::new(gif(30, 480, 270));
        const IMAGES: usize = 24;
        for workers in [1usize, 2, 3, 4, 6] {
            let mut runs = Vec::new();
            for _ in 0..3 {
                let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let start = std::time::Instant::now();
                let threads: Vec<_> = (0..workers)
                    .map(|_| {
                        let (next, bytes) = (next.clone(), bytes.clone());
                        std::thread::spawn(move || {
                            while next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < IMAGES {
                                decode(&bytes, MAX_FRAME_PIXELS).unwrap();
                            }
                        })
                    })
                    .collect();
                for t in threads {
                    t.join().unwrap();
                }
                runs.push(start.elapsed());
            }
            runs.sort();
            eprintln!("decoders={workers}: {IMAGES} GIF in {:?} (median)", runs[1]);
        }
    }

    fn gif(frames: usize, w: u16, h: u16) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut out);
            for i in 0..frames {
                let img =
                    RgbaImage::from_pixel(w as u32, h as u32, image::Rgba([i as u8, 0, 0, 255]));
                enc.encode_frame(Frame::from_parts(
                    img,
                    0,
                    0,
                    Delay::from_numer_denom_ms(50, 1),
                ))
                .unwrap();
            }
        }
        out
    }

    #[test]
    fn decodes_all_gif_frames_as_bgra() {
        let frames = decode(&gif(3, 4, 4), MAX_FRAME_PIXELS).unwrap();
        assert_eq!(frames.len(), 3);
        // 赤（R=2）が BGRA の3バイト目に来る
        assert_eq!(frames[2].buffer().as_raw()[2], 2);
    }

    #[test]
    fn huge_animations_are_thinned_out() {
        // 1フレーム 840x640 の上限ぎりぎり → 64MB に収まるよう間引く
        let frames = decode(&gif(40, 840, 640), MAX_FRAME_PIXELS).unwrap();
        assert!(
            frames.len() * 840 * 640 * 4 <= MAX_BYTES,
            "{}",
            frames.len()
        );
        assert!(
            frames.len() < 40,
            "frames should be thinned to fit the memory budget"
        );
        let total: Duration = frames
            .iter()
            .map(|frame| Duration::from(frame.delay()))
            .sum();
        assert_eq!(total, Duration::from_millis(2000));
    }

    #[test]
    fn animated_webp_preserves_multiple_frames_and_timing() {
        let frames = decode(
            include_bytes!("../tests/fixtures/animated.webp"),
            MAX_FRAME_PIXELS,
        )
        .unwrap();
        assert!(frames.len() > 1);
        assert!(frames
            .iter()
            .all(|frame| Duration::from(frame.delay()) >= Duration::from_millis(20)));
    }

    #[test]
    fn static_png_decodes_and_shrinks() {
        let img = RgbaImage::from_pixel(2000, 2000, image::Rgba([1, 2, 3, 255]));
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let frames = decode(&png, MAX_FRAME_PIXELS).unwrap();
        assert_eq!(frames.len(), 1);
        let (w, h) = frames[0].buffer().dimensions();
        assert!(w * h <= MAX_FRAME_PIXELS);
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used_and_keeps_byte_total() {
        let mut c = Cache::default();
        let mut dropped = Vec::new();
        for i in 0..MAX_CACHE_ENTRIES {
            c.insert(format!("k{i}"), Entry::Pending(Arc::new(()), false));
        }
        // 一番古い k0 を使い直すと、次に捨てられるのは k1
        c.touch("k0");
        // 描画が2回進めば、どれも画面から外れたものとして扱える
        c.begin_frame();
        c.begin_frame();
        c.insert("new".into(), Entry::Pending(Arc::new(()), false));
        c.evict("new", &mut dropped);
        assert_eq!(c.map.len(), MAX_CACHE_ENTRIES);
        assert!(c.contains_key("k0"));
        assert!(!c.contains_key("k1"));
        assert!(c.contains_key("new"));

        // 読み込み済みの画像はバイト数に入り、置き換え・削除で引かれる
        let img = render_image(RgbaImage::new(4, 4));
        let size = image_bytes(&img);
        assert!(size > 0);
        assert!(c.insert("k0".into(), Entry::Ready(img.clone())).is_none());
        assert_eq!(c.bytes, size);
        assert!(c.insert("k0".into(), Entry::Failed(None, 1)).is_some());
        assert_eq!(c.bytes, 0);
        c.insert("k2".into(), Entry::Ready(img));
        assert!(c.remove("k2").is_some());
        assert_eq!(c.bytes, 0);
        assert!(
            dropped.is_empty(),
            "読み込み中のものは GPU に何も持っていない"
        );
    }

    #[test]
    fn does_not_evict_images_shown_in_the_current_frames() {
        let mut c = Cache::default();
        let mut dropped = Vec::new();
        c.begin_frame();
        c.begin_frame();
        // 1 フレームで上限より多くの画像を使う
        for i in 0..MAX_CACHE_ENTRIES + 10 {
            c.insert(format!("k{i}"), Entry::Pending(Arc::new(()), false));
            c.evict(&format!("k{i}"), &mut dropped);
        }
        assert_eq!(c.map.len(), MAX_CACHE_ENTRIES + 10, "表示中は捨てない");
        // 2 フレーム後、使われなくなったものから上限まで捨てる
        c.begin_frame();
        c.begin_frame();
        c.touch("k0");
        c.insert("new".into(), Entry::Pending(Arc::new(()), false));
        c.evict("new", &mut dropped);
        assert_eq!(c.map.len(), MAX_CACHE_ENTRIES);
        assert!(c.contains_key("k0"));
        assert!(c.contains_key("new"));
    }
}

#[cfg(test)]
mod request_tests {
    use super::*;

    #[tokio::test]
    async fn stalled_image_response_times_out() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (release, done) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nx")
                .unwrap();
            let _ = done.recv_timeout(Duration::from_secs(5));
        });
        let client = image_client(Duration::from_millis(100)).unwrap();
        let start = std::time::Instant::now();
        let result = load_bytes(&client, &format!("http://{addr}/image")).await;
        let elapsed = start.elapsed();
        let _ = release.send(());
        server.join().unwrap();
        assert!(result.is_err(), "stalled body must not remain pending");
        assert!(
            elapsed >= Duration::from_millis(60) && elapsed < Duration::from_secs(3),
            "{elapsed:?}"
        );
    }

    #[tokio::test]
    async fn rejects_oversized_stream_without_content_length() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                .unwrap();
            let block = vec![0; 65536];
            for _ in 0..=MAX_DOWNLOAD_BYTES / block.len() {
                if socket.write_all(&block).is_err() {
                    break;
                }
            }
        });
        let client = image_client(Duration::from_secs(5)).unwrap();
        let error = load_bytes(&client, &format!("http://{addr}/large"))
            .await
            .unwrap_err();
        assert!(error.contains("上限"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn disk_cache_writes_replace_atomically_with_unique_temp_files() {
        let dir = std::env::temp_dir().join(format!("riscord-img-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("icon");
        std::thread::scope(|scope| {
            for i in 0..8u8 {
                let p = &p;
                scope.spawn(move || save_disk_cache(p, &[i; 4096]));
            }
        });
        let b = std::fs::read(&p).unwrap();
        assert_eq!(b.len(), 4096);
        assert!(b.iter().all(|&x| x == b[0]), "書き込みが混ざらない");
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(left.len(), 1, "一時ファイルが残らない");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_request_cannot_complete_a_new_request_for_the_same_uri() {
        let old = Arc::new(());
        let new = Arc::new(());
        let mut cache = HashMap::new();
        cache.insert("image", Entry::Pending(old.clone(), false));
        assert!(is_current_request(cache.get("image"), &old));
        cache.remove("image");
        assert!(!is_current_request(cache.get("image"), &old));
        cache.insert("image", Entry::Pending(new.clone(), false));
        assert!(!is_current_request(cache.get("image"), &old));
        assert!(is_current_request(cache.get("image"), &new));
        cache.insert("image", Entry::Failed(None, 1));
        assert!(!is_current_request(cache.get("image"), &new));
    }

    #[test]
    fn images_that_are_gone_are_not_fetched_again() {
        assert_eq!(retry_delay("404", 1), None);
        assert_eq!(retry_delay("403", 1), None);
        assert_eq!(retry_delay("timeout", 1), Some(RETRY_DELAY));
        assert_eq!(retry_delay("503", 3), Some(RETRY_DELAY * 4));
        assert!(retry_delay("503", 100).unwrap() <= Duration::from_secs(32 * 60));
        assert!(retry_delay("429", 1).unwrap() >= Duration::from_secs(600));
    }
}
