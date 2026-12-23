//! ダイアログ（Ctrl+K のクイックスイッチャー・削除の確認・着信）
use gpui::assets::IconName;
use gpui::component::input::Input;
use gpui::prelude::*;
use gpui::*;

use super::*;
use crate::app::{author_name, dm_icon_url};
use crate::color::Color32;
use crate::net::Cmd;

pub struct Hit {
    prefix: &'static str,
    label: String,
    sub: String,
    target: (Option<String>, Option<String>),
}

impl Root {
    pub fn join_server_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = &self.app.join_server;
        if !state.open {
            return None;
        }
        let busy = state.request.is_some();
        let error = state.error;
        let error_detail = state.error_detail.clone();
        let failed_code = state.failed_code.clone();
        let width = (self.app.screen_w - 32.0).clamp(0.0, 440.0);
        let mut content = card(SIDEBAR(), BORDER(), 8.0)
            .part(Part::DialogBox)
            .w(z(width))
            .p(z(20.0))
            .flex()
            .flex_col()
            .gap(z(12.0))
            .child(medium(
                tr!("サーバーに参加", "Join a server", "加入服务器"),
                20.0,
                WHITE(),
            ))
            .child(text(
                tr!(
                    "招待リンクまたは招待コードを入力してください。",
                    "Enter an invite link or invite code.",
                    "请输入邀请链接或邀请码。"
                ),
                14.0,
                TEXT(),
            ))
            .child(Input::new(&self.inp.join_invite).disabled(busy).h(z(40.0)));
        if error {
            content = content.child(text(
                if failed_code.is_some() {
                    error_detail.as_deref().unwrap_or(tr!(
                        "参加できませんでした。接続を確認してください。",
                        "Couldn't join. Check your connection.",
                        "无法加入。请检查网络连接。"
                    ))
                } else {
                    tr!(
                        "この接続先の有効な招待リンクまたはコードを入力してください。",
                        "Enter a valid invite link or code for this service.",
                        "请输入适用于当前服务的有效邀请链接或代码。"
                    )
                },
                14.0,
                RED(),
            ));
        }
        if let Some(code) = failed_code.filter(|_| error) {
            content = content.child(
                text_button(
                    "join_browser",
                    tr!("ブラウザーで開く", "Open in browser", "在浏览器中打开"),
                )
                .on_click(cx.listener(move |this, _, _, _| {
                    crate::app::open_url(&this.app.service.invite_url(&code));
                })),
            );
        }
        content = content.child(
            div()
                .flex()
                .justify_end()
                .gap(z(8.0))
                .child(
                    text_button("join_cancel", tr!("閉じる", "Close", "关闭")).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.app.join_server.open = false;
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    fill_button(
                        "join_confirm",
                        if busy {
                            tr!("参加中…", "Joining…", "正在加入…")
                        } else {
                            tr!("参加する", "Join", "加入")
                        },
                        BLURPLE(),
                        Color32::WHITE,
                        !busy,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.app.submit_join_server();
                        cx.notify();
                    })),
                ),
        );
        let close = cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.app.join_server.open = false;
            cx.notify();
        });
        Some(modal("join_server_modal", content, close, 170).into_any_element())
    }

    /// スイッチャーの候補（最大10件、よく合うものから）
    fn switcher_hits(&self) -> Vec<Hit> {
        let a = &self.app;
        let Some((query, _)) = &a.switcher else {
            return Vec::new();
        };
        let q = query.trim().to_lowercase();
        let score = |name: &str| -> Option<u8> {
            let n = name.to_lowercase();
            if q.is_empty() {
                Some(2)
            } else if n.starts_with(&q) {
                Some(0)
            } else if n.contains(&q) {
                Some(1)
            } else {
                None
            }
        };
        let mut hits: Vec<(u8, Hit)> = Vec::new();
        for c in &a.dms {
            let label = c.dm_label();
            if let Some(s) = score(&label) {
                hits.push((
                    s,
                    Hit {
                        prefix: "@",
                        label,
                        sub: String::new(),
                        target: (None, Some(c.id.clone())),
                    },
                ));
            }
        }
        if !q.is_empty() {
            for g in &a.guilds {
                if let Some(s) = score(&g.name) {
                    hits.push((
                        s,
                        Hit {
                            prefix: "",
                            label: g.name.clone(),
                            sub: tr!("サーバー", "Server", "服务器").into(),
                            target: (Some(g.id.clone()), None),
                        },
                    ));
                }
                for c in a
                    .channels
                    .get(&g.id)
                    .into_iter()
                    .flatten()
                    .filter(|c| c.is_text())
                {
                    let name = c.name.clone().unwrap_or_default();
                    if let Some(s) = score(&name) {
                        hits.push((
                            s,
                            Hit {
                                prefix: "#",
                                label: name,
                                sub: g.name.clone(),
                                target: (Some(g.id.clone()), Some(c.id.clone())),
                            },
                        ));
                    }
                }
            }
        }
        // QuickSwitcherPins: 決めたチャンネル・サーバーを、合っていれば一番上に
        if a.plugins.on("quick-switcher-pins") {
            let pins: Vec<String> = a
                .plugins
                .opt_str("quick-switcher-pins", "pins")
                .split([',', ' ', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            for (s, h) in hits.iter_mut() {
                let id = h.target.1.as_ref().or(h.target.0.as_ref());
                if id.is_some_and(|id| pins.contains(id)) {
                    *s = 0;
                    h.sub = format!("📌 {}", h.sub);
                }
            }
            // 何も打っていないときもサーバーのチャンネルを出す
            if q.is_empty() {
                for (gid, chs) in &a.channels {
                    for c in chs.iter().filter(|c| pins.contains(&c.id)) {
                        hits.push((
                            0,
                            Hit {
                                prefix: "#",
                                label: c.name.clone().unwrap_or_default(),
                                sub: format!(
                                    "📌 {}",
                                    a.guilds
                                        .iter()
                                        .find(|g| &g.id == gid)
                                        .map(|g| g.name.as_str())
                                        .unwrap_or("")
                                ),
                                target: (Some(gid.clone()), Some(c.id.clone())),
                            },
                        ));
                    }
                }
            }
        }
        hits.sort_by_key(|(s, h)| (*s, !h.sub.starts_with('📌')));
        hits.truncate(10);
        hits.into_iter().map(|(_, h)| h).collect()
    }

    fn switcher_go(&mut self, target: (Option<String>, Option<String>)) {
        self.app.switcher = None;
        let before = (self.app.sel_guild.clone(), self.app.sel_channel.clone());
        self.app.select(target.0, target.1);
        self.after_move(before);
        self.app.focus_input = true;
    }

    /// スイッチャーのキー操作。使ったら true
    pub fn switcher_key(&mut self, key: &str) -> bool {
        let hits = self.switcher_hits();
        let n = hits.len();
        let Some(sw) = self.app.switcher.as_mut() else {
            return false;
        };
        match key {
            "down" if n > 0 => sw.1 = (sw.1 + 1) % n,
            "up" if n > 0 => sw.1 = (sw.1 + n - 1) % n,
            "enter" => {
                if let Some(h) = hits.into_iter().nth(sw.1.min(n.saturating_sub(1))) {
                    self.switcher_go(h.target);
                }
            }
            "escape" => self.app.switcher = None,
            _ => return false,
        }
        true
    }

    pub fn switcher_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (query, sel) = self.app.switcher.clone()?;
        let hits = self.switcher_hits();
        let sel = sel.min(hits.len().saturating_sub(1));
        let w = (self.app.screen_w - 48.0).clamp(0.0, 540.0);
        let mut rows = div().flex().flex_col();
        if hits.is_empty() {
            rows = rows.child(
                text(
                    tr!("見つかりませんでした", "Nothing found", "未找到"),
                    14.0,
                    MUTED(),
                )
                .mt(z(8.0)),
            );
        }
        for (i, h) in hits.into_iter().enumerate() {
            let on = i == sel;
            let target = h.target.clone();
            rows = rows.child(
                div()
                    .id(("hit", i))
                    .h(z(36.0))
                    .px(z(12.0))
                    .rounded(z(6.0))
                    .flex()
                    .items_center()
                    .gap(z(8.0))
                    .cursor_pointer()
                    .when(on, |d| d.bg(SELECTED()))
                    .hover(|s| s.bg(if on { SELECTED() } else { HOVER() }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.switcher_go(target.clone());
                        cx.notify();
                    }))
                    .child(
                        div()
                            .w(z(14.0))
                            .text_size(z(18.0))
                            .text_color(FAINT())
                            .child(h.prefix),
                    )
                    .child(
                        line(h.label, 15.0, if on { WHITE() } else { TEXT() })
                            .font_weight(FontWeight::MEDIUM)
                            .flex_1(),
                    )
                    .child(line(h.sub, 12.0, FAINT()).max_w(z(180.0))),
            );
        }
        let content = card(SIDEBAR(), BORDER(), 8.0)
            .part(Part::DialogBox)
            .p(z(16.0))
            .w(z(w))
            .flex()
            .flex_col()
            .child(medium(
                tr!(
                    "どこに行きますか？",
                    "Where would you like to go?",
                    "你想去哪里？"
                ),
                18.0,
                WHITE(),
            ))
            .child(
                div()
                    .mt(z(10.0))
                    .bg(BG())
                    .border_1()
                    .border_color(DIVIDER())
                    .rounded(z(8.0))
                    .px(z(8.0))
                    .text_size(z(18.0))
                    .child(Input::new(&self.inp.switcher).appearance(false).h(z(46.0))),
            )
            .child(
                text(
                    if query.trim().is_empty() {
                        tr!("最近の会話", "Recent conversations", "最近的对话")
                    } else {
                        tr!("検索結果", "Search results", "搜索结果")
                    },
                    12.0,
                    FAINT(),
                )
                .mt(z(10.0))
                .mb(z(4.0)),
            )
            .child(rows)
            .child(
                text(
                    tr!(
                        "↑↓ で選択 · Enter で移動 · Esc で閉じる",
                        "↑↓ to select · Enter to go · Esc to close",
                        "↑↓ 选择 · Enter 前往 · Esc 关闭"
                    ),
                    11.0,
                    FAINT(),
                )
                .mt(z(10.0)),
            );
        let close = cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.app.switcher = None;
            cx.notify();
        });
        Some(modal("switcher", content, close, 170).into_any_element())
    }

    /// 削除の確認
    pub fn delete_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let m = self.app.pending_delete.clone()?;
        let w = (self.app.screen_w - 56.0).clamp(0.0, 440.0);
        let preview_h = 180.0;
        let content = card(SIDEBAR(), BORDER(), 8.0)
            .part(Part::DialogBox)
            .p(z(20.0))
            .w(z(w))
            .flex()
            .flex_col()
            .child(medium(
                tr!("メッセージを削除", "Delete Message", "删除消息"),
                20.0,
                WHITE(),
            ))
            .child(
                text(
                    tr!(
                        "このメッセージを削除しますか？",
                        "Delete this message?",
                        "要删除这条消息吗？"
                    ),
                    15.0,
                    TEXT(),
                )
                .mt(z(8.0)),
            )
            .child(
                card(BG(), DIVIDER(), 8.0)
                    .mt(z(12.0))
                    .p(z(12.0))
                    .flex()
                    .flex_col()
                    .child(
                        line(author_name(&m).to_string(), 15.0, WHITE())
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .child(
                        div()
                            .id("delete_preview")
                            .max_h(z(preview_h))
                            .overflow_y_scroll()
                            .child(text(m.content.clone(), 14.0, TEXT())),
                    ),
            )
            .child(
                text(
                    tr!(
                        "ヒント: Shift を押しながら削除すると、この確認を省けます",
                        "Tip: hold Shift while deleting to skip this confirmation",
                        "提示：按住 Shift 删除可跳过此确认"
                    ),
                    12.0,
                    FAINT(),
                )
                .mt(z(10.0)),
            )
            .child(
                div()
                    .mt(z(16.0))
                    .flex()
                    .justify_end()
                    .gap(z(8.0))
                    .child(
                        text_button("delete_cancel", tr!("キャンセル", "Cancel", "取消"))
                            .min_w(z(96.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.pending_delete = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        fill_button(
                            "delete_ok",
                            tr!("削除", "Delete", "删除"),
                            RED(),
                            Color32::WHITE,
                            true,
                        )
                        .min_w(z(96.0))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(m) = this.app.pending_delete.take() {
                                this.app.send(Cmd::Delete {
                                    channel_id: m.channel_id,
                                    id: m.id,
                                });
                            }
                            cx.notify();
                        })),
                    ),
            );
        let close = cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.app.pending_delete = None;
            cx.notify();
        });
        Some(modal("delete_modal", content, close, 170).into_any_element())
    }

    /// 長文を何通かに分けて送る前の確認
    pub fn split_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let n = self.app.pending_split.as_ref()?.parts;
        let w = (self.app.screen_w - 56.0).clamp(0.0, 440.0);
        let content = card(SIDEBAR(), BORDER(), 8.0)
            .part(Part::DialogBox)
            .p(z(20.0))
            .w(z(w))
            .flex()
            .flex_col()
            .child(medium(
                tr!(
                    "{n} 通に分けて送信しますか？",
                    "Send as {n} messages?",
                    "分成 {n} 条发送吗？",
                ),
                20.0,
                WHITE(),
            ))
            .child(
                text(
                    tr!(
                        "本文が 1 通の上限を超えています。続けて何通も送ると、Discord にスパムと判断されることがあります。",
                        "This is longer than one message allows. Sending many messages in a row can be treated as spam by Discord.",
                        "正文超过了单条消息的上限。连续发送多条消息可能会被 Discord 视为垃圾信息。"
                    ),
                    15.0,
                    TEXT(),
                )
                .mt(z(8.0)),
            )
            .child(
                div()
                    .mt(z(20.0))
                    .flex()
                    .justify_end()
                    .gap(z(8.0))
                    .child(
                        text_button("split_cancel", tr!("キャンセル", "Cancel", "取消"))
                            .min_w(z(96.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.pending_split = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        fill_button(
                            "split_ok",
                            tr!("分けて送信", "Send", "分开发送"),
                            BLURPLE(),
                            Color32::WHITE,
                            true,
                        )
                        .min_w(z(96.0))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.app.confirm_split();
                            sync(&this.inp.compose, &this.app.input, window, cx);
                            cx.notify();
                        })),
                    ),
            );
        let close = cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.app.pending_split = None;
            cx.notify();
        });
        Some(modal("split_modal", content, close, 170).into_any_element())
    }

    /// サーバーから脱退する前の確認
    pub fn leave_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let gid = self.app.confirm_leave.clone()?;
        let name = self
            .app
            .guilds
            .iter()
            .find(|g| g.id == gid)
            .map(|g| g.name.clone())
            .unwrap_or_default();
        let w = (self.app.screen_w - 56.0).clamp(0.0, 440.0);
        let content = card(SIDEBAR(), BORDER(), 8.0)
            .part(Part::DialogBox)
            .p(z(20.0))
            .w(z(w))
            .flex()
            .flex_col()
            .child(medium(tr!("「{name}」から脱退", "Leave \"{name}\"", "退出“{name}”",), 20.0, WHITE()))
            .child(
                text(
                    tr!("本当に脱退しますか？ 招待されない限り、再び参加することはできません。", "Are you sure you want to leave? You won't be able to rejoin unless you're invited again.", "确定要退出吗？除非再次受到邀请，否则将无法重新加入。"),
                    15.0,
                    TEXT(),
                )
                .mt(z(8.0)),
            )
            .child(
                div()
                    .mt(z(20.0))
                    .flex()
                    .justify_end()
                    .gap(z(8.0))
                    .child(
                        text_button("leave_cancel", tr!("キャンセル", "Cancel", "取消"))
                            .min_w(z(96.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.confirm_leave = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        fill_button("leave_ok", tr!("サーバーから脱退", "Leave Server", "退出服务器"), RED(), Color32::WHITE, true)
                            .min_w(z(96.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(gid) = this.app.confirm_leave.take() {
                                    this.app.api(crate::net::ApiCall::LeaveGuild(gid));
                                }
                                cx.notify();
                            })),
                    ),
            );
        let close = cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.app.confirm_leave = None;
            cx.notify();
        });
        Some(modal("leave_modal", content, close, 170).into_any_element())
    }

    /// サポートサーバーに参加するか（Discord でログインしたとき、未参加で「もう表示しない」でなければ）
    pub fn support_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let name = self.app.support.prompt.clone()?;
        let dont_show = self.app.support.dont_show_again;
        let w = (self.app.screen_w - 56.0).clamp(0.0, 440.0);
        let content = card(SIDEBAR(), BORDER(), 8.0)
            .part(Part::DialogBox)
            .p(z(20.0))
            .w(z(w))
            .flex()
            .flex_col()
            .child(medium(
                tr!(
                    "「{name}」に参加しますか？",
                    "Join \"{name}\"?",
                    "加入“{name}”吗？",
                ),
                20.0,
                WHITE(),
            ))
            .child(
                text(
                    tr!(
                        "Riscord のサポートサーバーです。不具合の報告や質問、新しい版のお知らせはここで行っています。参加しなくても Riscord はそのまま使えます。あとから設定の「バージョン」でも参加できます。",
                        "This is Riscord's support server, for bug reports, questions and release news. Riscord works the same whether you join or not. You can also join later from Settings → Version.",
                        "这是 Riscord 的支持服务器，用于报告问题、提问以及发布新版本通知。不加入也可以照常使用 Riscord。之后也可以在设置的“版本”中加入。"
                    ),
                    15.0,
                    TEXT(),
                )
                .mt(z(8.0)),
            )
            .child(
                // 「参加しない」と一緒に選んだときだけ効く
                div()
                    .id("support_dont_show")
                    .mt(z(16.0))
                    .flex()
                    .items_center()
                    .gap(z(8.0))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.app.support.dont_show_again = !this.app.support.dont_show_again;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .size(z(18.0))
                            .rounded(z(4.0))
                            .border_1()
                            .border_color(BORDER())
                            .when(dont_show, |d| d.bg(BLURPLE()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(dont_show, |d| {
                                d.child(icon(gpui::assets::IconName::Check, 14.0, Color32::WHITE))
                            }),
                    )
                    .child(text(
                        tr!("もう表示しない", "Don't show again", "不再显示"),
                        15.0,
                        MUTED(),
                    )),
            )
            .child(
                div()
                    .mt(z(20.0))
                    .flex()
                    .justify_end()
                    .gap(z(8.0))
                    .child(
                        text_button("support_no", tr!("参加しない", "No thanks", "不加入"))
                            .min_w(z(96.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.support_decline();
                                cx.notify();
                            })),
                    )
                    .child(
                        fill_button(
                            "support_ok",
                            tr!("参加する", "Join", "加入"),
                            BLURPLE(),
                            Color32::WHITE,
                            true,
                        )
                        .min_w(z(96.0))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.app.support_join();
                            cx.notify();
                        })),
                    ),
            );
        // 外側を押して閉じたときは答えていないので、次にログインしたときにまた聞く
        let close = cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.app.support.prompt = None;
            cx.notify();
        });
        Some(modal("support_modal", content, close, 170).into_any_element())
    }

    /// 着信（DM 通話で呼ばれている）
    pub fn incoming_call(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let a = &self.app;
        let me = a.me.as_ref()?;
        let here = a.voice_channel().map(|(_, c, _)| c.clone());
        let (cid, _) = a
            .calls
            .iter()
            .find(|(cid, r)| r.contains(&me.id) && here.as_deref() != Some(cid.as_str()))?;
        let cid = cid.clone();
        let ch = a.dms.iter().find(|c| c.id == cid);
        let name = ch
            .map(|c| c.dm_label())
            .unwrap_or_else(|| tr!("不明", "Unknown", "未知").into());
        let url = ch.and_then(|c| dm_icon_url(a.cdn(), c));
        let (c1, c2) = (cid.clone(), cid.clone());
        let ring = div()
            .absolute()
            .inset(z(-6.0))
            .rounded_full()
            .border_2()
            .border_color(GREEN().gamma_multiply(0.6))
            .with_animation(
                "incoming_pulse",
                Animation::new(std::time::Duration::from_millis(900)).repeat(),
                |d, t| d.opacity(1.0 - t),
            );
        let card = div()
            .w(z(260.0))
            .bg(RAIL())
            .rounded(z(12.0))
            .p(z(20.0))
            .shadow(popup_shadow())
            .flex()
            .flex_col()
            .items_center()
            .child(div().relative().size(z(80.0)).child(ring).child(avatar(
                url.as_deref(),
                80.0,
                &name,
                40.0,
                BLURPLE(),
            )))
            .child(medium(name.clone(), 18.0, WHITE()).mt(z(12.0)))
            .child(text(
                tr!("着信中…", "Incoming call…", "来电中…"),
                13.0,
                MUTED(),
            ))
            .child(
                div()
                    .mt(z(16.0))
                    .flex()
                    .gap(z(40.0))
                    .child(
                        round("call_decline", IconName::PhoneOff, RED())
                            .tooltip(tip(tr!("拒否", "Decline", "拒绝")))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let a = &mut this.app;
                                if let (Some(r), Some(me)) = (a.calls.get_mut(&c1), &a.me) {
                                    r.retain(|u| u != &me.id);
                                }
                                a.send(Cmd::StopRinging(c1.clone()));
                                cx.notify();
                            })),
                    )
                    .child(
                        round("call_answer", IconName::Phone, GREEN())
                            .tooltip(tip(tr!("応答", "Answer", "接听")))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.app.join_voice(None, c2.clone(), false);
                                cx.notify();
                            })),
                    ),
            );
        Some(
            div()
                .absolute()
                .top(z(72.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(card)
                .into_any_element(),
        )
    }
}

fn round(id: &'static str, name: IconName, bg: Color32) -> Stateful<Div> {
    div()
        .id(id)
        .size(z(56.0))
        .rounded_full()
        .bg(bg)
        .hover(move |s| s.bg(bg.lerp_to_gamma(Color32::WHITE, 0.12)))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .child(icon(name, 24.0, Color32::WHITE))
}
