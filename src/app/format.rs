//! 表示のための小さな関数（時刻・名前・アイコンや絵文字の URL・メンションとリンクの書き換え）
//! （app.rs から分けたもの。App の外のただの関数と型）

use super::*;
use crate::service::Cdn;

pub fn local_dt(ts: &str) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| t.with_timezone(&Local))
}

pub fn fmt_time(ts: &str) -> String {
    let Some(t) = local_dt(ts) else {
        return String::new();
    };
    let today = Local::now().date_naive();
    let d = t.date_naive();
    if d == today {
        tr!("今日 {}", "Today at {}", "今天 {}", t.format("%H:%M"))
    } else if today.pred_opt() == Some(d) {
        tr!("昨日 {}", "Yesterday at {}", "昨天 {}", t.format("%H:%M"))
    } else {
        t.format("%Y/%m/%d %H:%M").to_string()
    }
}

pub fn name_color(id: &str) -> Color32 {
    let h = id
        .bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let palette = [
        Color32::from_rgb(0x5a, 0xb4, 0xf0),
        Color32::from_rgb(0xf0, 0x8c, 0x5a),
        Color32::from_rgb(0x7c, 0xd0, 0x7a),
        Color32::from_rgb(0xd0, 0x7a, 0xc8),
        Color32::from_rgb(0xe8, 0xc8, 0x50),
        Color32::from_rgb(0x8a, 0x9c, 0xf5),
    ];
    palette[(h as usize) % palette.len()]
}

pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    if words.len() > 1 {
        words
            .iter()
            .filter_map(|w| w.chars().next())
            .take(3)
            .collect()
    } else {
        name.chars().take(2).collect()
    }
}

/// AutoAnimate（動くアイコンを常に動かす）と High-Res Profile Images（大きい画像）。App が毎回の poll で入れる
pub static ICON_ANIMATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub static ICON_HIRES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// アイコンの拡張子と大きさ（同梱プラグインの設定を反映）
fn icon_ext(hash: &str, size: u32) -> (&'static str, u32) {
    use std::sync::atomic::Ordering::Relaxed;
    let ext = if hash.starts_with("a_") && ICON_ANIMATE.load(Relaxed) {
        "gif"
    } else {
        "png"
    };
    (ext, if ICON_HIRES.load(Relaxed) { 512 } else { size })
}

pub fn user_avatar_url(cdn: Cdn, u: &User) -> String {
    match &u.avatar {
        Some(h) => {
            let (ext, size) = icon_ext(h, 80);
            format!("{}/avatars/{}/{}.{ext}?size={size}", cdn.media, u.id, h)
        }
        None => {
            let n = u.id.parse::<u64>().map(|i| (i >> 22) % 6).unwrap_or(0);
            if cdn.fluxer {
                format!("{}/avatars/{n}.png", cdn.static_cdn)
            } else {
                format!("{}/embed/avatars/{n}.png", cdn.media)
            }
        }
    }
}

/// CDN のハッシュ（英数字と _）だけを URL に入れる
fn cdn_hash(h: &str) -> Option<&str> {
    (!h.is_empty() && h.len() <= 64 && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .then_some(h)
}

/// サーバー別のアバター。なければユーザーのアバター（動くアバターも軽くするため静止画で取る）
pub fn member_avatar_url(cdn: Cdn, guild_id: &str, user: &User, member: Option<&Member>) -> String {
    match member.and_then(|m| m.avatar.as_deref()).and_then(cdn_hash) {
        Some(h) => {
            let (ext, size) = icon_ext(h, 80);
            format!(
                "{}/guilds/{guild_id}/users/{}/avatars/{h}.{ext}?size={size}",
                cdn.media, user.id
            )
        }
        None => user_avatar_url(cdn, user),
    }
}

/// アバターデコレーションの画像（静止画。動く版は CPU とメモリを使うので取らない）
pub fn decoration_url(cdn: Cdn, asset: &str) -> Option<String> {
    // Fluxer にはアバターデコレーションが無い
    if cdn.fluxer {
        return None;
    }
    cdn_hash(asset).map(|a| {
        format!(
            "{}/avatar-decoration-presets/{a}.png?size=96&passthrough=false",
            cdn.media
        )
    })
}

/// メンバー（サーバー別 → ユーザー）か、ユーザーのデコレーション
pub fn decoration_for(cdn: Cdn, user: &User, member: Option<&Member>) -> Option<String> {
    member
        .and_then(Member::decoration_asset)
        .or_else(|| user.decoration_asset())
        .and_then(|a| decoration_url(cdn, a))
}

pub fn guild_icon_url(cdn: Cdn, g: &Guild) -> Option<String> {
    g.icon.as_ref().map(|h| {
        let (ext, size) = icon_ext(h, 96);
        format!("{}/icons/{}/{}.{ext}?size={size}", cdn.media, g.id, h)
    })
}

pub fn dm_icon_url(cdn: Cdn, c: &Channel) -> Option<String> {
    if let Some(h) = &c.icon {
        Some(format!(
            "{}/channel-icons/{}/{}.png?size=80",
            cdn.media, c.id, h
        ))
    } else if c.recipients.len() == 1 {
        Some(user_avatar_url(cdn, &c.recipients[0]))
    } else {
        None
    }
}

pub fn member_role_color(member: &Member, roles: &[Role]) -> Option<Color32> {
    let role = roles
        .iter()
        .filter(|r| member.roles.contains(&r.id))
        .max_by_key(|r| r.position)?;
    (role.color != 0).then(|| {
        Color32::from_rgb(
            (role.color >> 16) as u8,
            (role.color >> 8) as u8,
            role.color as u8,
        )
    })
}

/// 幅・高さを最大サイズに収まるよう縮める
pub fn fit_size(w: Option<u32>, h: Option<u32>, max: (f32, f32)) -> Option<(f32, f32)> {
    let (w, h) = (w? as f32, h? as f32);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let scale = (max.0 / w).min(max.1 / h).min(1.0);
    Some((w * scale, h * scale))
}

/// チャット内の画像の大きさ。スマホのスクショのような縦長は、枠の高さのままだと
/// 細すぎて読めないので、高さが幅の 1.5 倍を超えるものは高さを 1.75 倍（最大 720）まで伸ばす
pub fn fit_media(w: Option<u32>, h: Option<u32>, max: (f32, f32)) -> Option<(f32, f32)> {
    let (iw, ih) = (w? as f32, h? as f32);
    let tall = iw > 0.0 && ih > iw * 1.5;
    let max = if tall {
        (max.0, (max.1 * 1.75).min(720.0).max(max.1))
    } else {
        max
    };
    fit_size(w, h, max)
}

/// Discordのメディアプロキシで縮小版を取る（GIFはアニメを残すため原寸）
pub fn resized(proxy: Option<&str>, url: &str, size: (f32, f32)) -> String {
    if url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .ends_with(".gif")
    {
        return url.to_owned();
    }
    let base = proxy.unwrap_or(url);
    let path = base.split(['?', '#']).next().unwrap_or("").to_lowercase();
    if base.contains("media.discordapp.net") && !path.ends_with(".gif") {
        let sep = if base.contains('?') { '&' } else { '?' };
        let ppp = 2.0; // 高DPI用に倍で取る
                       // WebP は animated=true を付けないとプロキシが1枚目だけにしてしまう
        let anim = if path.ends_with(".webp") {
            "&animated=true"
        } else {
            ""
        };
        format!(
            "{base}{sep}width={}&height={}{anim}",
            (size.0 * ppp) as u32,
            (size.1 * ppp) as u32
        )
    } else {
        base.to_string()
    }
}

/// スタンプ（Lottie・APNG・GIF をデコードしたもの。アニメは gpui が進める）
pub enum StickerState {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

impl Drop for StickerState {
    fn drop(&mut self) {
        if let Self::Ready(image) = self {
            images::release(image.clone());
        }
    }
}

pub fn embed_big_media(e: &Embed) -> Option<&model::EmbedMedia> {
    e.image.as_ref().or_else(|| {
        if e.kind.as_deref() == Some("video") || e.video.is_some() {
            e.thumbnail.as_ref()
        } else {
            None
        }
    })
}

pub enum Seg<'a> {
    Text(&'a str),
    Emoji {
        name: &'a str,
        id: &'a str,
        animated: bool,
    },
}

/// 本文を文字列とカスタム絵文字 `<:名前:id>` / `<a:名前:id>` に分ける
pub fn split_emoji(s: &str) -> Vec<Seg<'_>> {
    let mut out = Vec::new();
    let mut rest = s;
    let mut text_start = 0usize;
    let mut pos = 0usize;
    while let Some(i) = rest.find('<') {
        let at = pos + i;
        let tail = &s[at..];
        if let Some((len, seg)) = parse_emoji(tail) {
            if text_start < at {
                out.push(Seg::Text(&s[text_start..at]));
            }
            out.push(seg);
            pos = at + len;
            text_start = pos;
        } else {
            pos = at + 1;
        }
        rest = &s[pos..];
    }
    if text_start < s.len() {
        out.push(Seg::Text(&s[text_start..]));
    }
    out
}

pub fn parse_emoji(t: &str) -> Option<(usize, Seg<'_>)> {
    let end = t.find('>')?;
    let inner = &t[1..end];
    let (animated, inner) = match inner.strip_prefix("a:") {
        Some(r) => (true, r),
        None => (false, inner.strip_prefix(':')?),
    };
    let (name, id) = inner.split_once(':')?;
    let ok_name = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    let ok_id = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
    (ok_name && ok_id).then_some((end + 1, Seg::Emoji { name, id, animated }))
}

pub fn emoji_url(cdn: Cdn, id: &str, animated: bool) -> String {
    // GIFは末尾が .gif でないとアニメ再生されないので、サイズ指定を付けない
    if animated {
        emoji_cdn_url(cdn, id, "gif", None)
    } else {
        emoji_cdn_url(cdn, id, "png", Some(64))
    }
}

/// カスタム絵文字の CDN の URL（拡張子とサイズを選ぶ）。URL の組み立てはここにまとめる
pub fn emoji_cdn_url(cdn: Cdn, id: &str, ext: &str, size: Option<u32>) -> String {
    match size {
        Some(size) => format!("{}/emojis/{id}.{ext}?size={size}", cdn.media),
        None => format!("{}/emojis/{id}.{ext}", cdn.media),
    }
}

/// プロフィールのバナー画像
pub fn banner_url(cdn: Cdn, user_id: &str, hash: &str) -> String {
    format!("{}/banners/{user_id}/{hash}.png?size=600", cdn.media)
}

/// 本文の <#id>・<@id>・<@!id>・<@&id> を本家と同じく「#チャンネル名」「@名前」「@ロール名」にする（ID のまま見せない）
pub fn resolve_mentions<'a>(
    content: &'a str,
    m: &Message,
    channels: &HashMap<String, Vec<Channel>>,
    threads: &HashMap<String, Vec<Channel>>,
    roles: &[Role],
) -> std::borrow::Cow<'a, str> {
    if !content.contains("<#") && !content.contains("<@") {
        return std::borrow::Cow::Borrowed(content);
    }
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = tail.find('>');
        let token = end.map(|e| &tail[1..e]);
        let name = token.and_then(|t| {
            let (kind, id) = if let Some(id) = t.strip_prefix("@&") {
                ('&', id)
            } else if let Some(id) = t.strip_prefix("@!") {
                ('@', id)
            } else if let Some(id) = t.strip_prefix('@') {
                ('@', id)
            } else {
                let id = t.strip_prefix('#')?;
                ('#', id)
            };
            if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(match kind {
                '#' => format!(
                    "#{}",
                    // ほとんどは同じサーバーのチャンネルなので、そこを先に見る（全サーバーの全チャンネルを毎回なめない）
                    // スレッド・フォーラムの投稿へのリンクもある
                    m.guild_id
                        .as_ref()
                        .and_then(|g| channels
                            .get(g)
                            .into_iter()
                            .chain(threads.get(g))
                            .flatten()
                            .find(|c| c.id == id))
                        .or_else(|| {
                            channels
                                .values()
                                .chain(threads.values())
                                .flatten()
                                .find(|c| c.id == id)
                        })
                        .and_then(|c| c.name.clone())
                        .unwrap_or_else(
                            || tr!("不明なチャンネル", "Unknown channel", "未知频道").into()
                        )
                ),
                '&' => format!(
                    "@{}",
                    roles.iter().find(|r| r.id == id).map_or(
                        tr!("不明なロール", "Unknown role", "未知身份组"),
                        |r| r.name.as_str()
                    )
                ),
                _ => format!(
                    "@{}",
                    m.mentions.iter().find(|u| u.id == id).map_or(
                        tr!("不明なユーザー", "Unknown user", "未知用户"),
                        |u| u.display()
                    )
                ),
            })
        });
        match (name, end) {
            (Some(name), Some(e)) => {
                out.push_str(&name);
                rest = &tail[e + 1..];
            }
            _ => {
                out.push('<');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

/// 本文中の http(s) URL の位置（バイト範囲）。末尾の句読点や対応しない ) は含めない
pub fn find_links(s: &str) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = s[from..].find("http").map(|i| from + i) {
        let t = &s[i..];
        let boundary = i == 0
            || !s[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric());
        if !boundary || !(t.starts_with("https://") || t.starts_with("http://")) {
            from = i + 4;
            continue;
        }
        let mut end = t
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`'))
            .unwrap_or(t.len());
        // 括弧の数は一度だけ数え、末尾を削るたびに差し引く
        let mut opens = t[..end].matches('(').count();
        let mut closes = t[..end].matches(')').count();
        while let Some(c) = t[..end].chars().next_back() {
            let unbalanced = c == ')' && opens < closes;
            if matches!(
                c,
                '.' | ',' | ':' | ';' | '!' | '?' | '\'' | '*' | '_' | '~' | '|'
            ) || unbalanced
            {
                end -= c.len_utf8();
                match c {
                    ')' => closes -= 1,
                    '(' => opens -= 1,
                    _ => {}
                }
            } else {
                break;
            }
        }
        if end > t.find("://").unwrap() + 3 {
            out.push(i..i + end);
        }
        from = i + end.max(4);
    }
    out
}
