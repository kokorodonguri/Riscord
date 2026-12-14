//! ログイン画面（QR コード・メールアドレスとパスワード・二段階認証）。
//! 上の切り替えで Discord か Fluxer を選ぶ。Fluxer では QR コードの代わりにハンドオフのコードを出す
use gpui::component::input::Input;
use gpui::prelude::*;
use gpui::*;

use super::*;
use crate::app::{HandoffSession, QrSession};
use crate::color::Color32;
use crate::login;

/// 入力欄（暗い箱）
fn login_input(state: &Entity<gpui::component::input::InputState>, busy: bool) -> Div {
    div()
        .w_full()
        .bg(RAIL())
        .border_1()
        .border_color(BORDER())
        .rounded(z(6.0))
        .px(z(4.0))
        .child(
            Input::new(state)
                .appearance(false)
                .disabled(busy)
                .h(z(40.0)),
        )
}

fn label(s: &'static str) -> Div {
    text(s, 12.0, MUTED()).mb(z(6.0))
}

impl Root {
    /// 送信（Enter かボタン）
    pub fn login_submit(&mut self, cx: &mut Context<Self>) {
        let a = &mut self.app;
        if a.login.busy.is_some() {
            return;
        }
        a.login_error = None;
        if let Some(ticket) = a.login.mfa_ticket.clone() {
            if !a.login.mfa_code.trim().is_empty() {
                let fluxer = a.login_fluxer().then(|| a.login_instance());
                a.login.busy = Some(login::mfa(
                    &a.waker,
                    fluxer,
                    ticket,
                    a.login.mfa_code.trim().to_string(),
                ));
            }
        } else {
            if !a.login.email.trim().is_empty() && !a.login.password.is_empty() {
                let fluxer = a.login_fluxer().then(|| a.login_instance());
                a.login.busy = Some(login::password(
                    &a.waker,
                    fluxer,
                    a.login.email.trim().to_string(),
                    a.login.password.clone(),
                ));
            }
        }
        cx.notify();
    }

    pub fn login_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let wide = self.app.screen_w >= 760.0;
        // つなぎ始めたら（backend あり）ホーム画面を出すので、ここに来るのは未ログインのときだけ
        let card = if wide {
            div()
                .flex()
                .flex_row()
                .items_start()
                .child(
                    div()
                        .w(z(720.0 - 240.0 - 64.0))
                        .child(self.login_form(window, cx)),
                )
                .child(div().mx(z(32.0)).w(px(1.0)).h(z(300.0)).bg(DIVIDER()))
                .child(div().w(z(240.0)).child(self.login_side(cx)))
        } else {
            div()
                .flex()
                .flex_col()
                .child(self.login_form(window, cx))
                .child(div().my(z(24.0)).child(hline(DIVIDER())))
                .child(self.login_side(cx))
        };
        let notice = if self.app.login_fluxer() {
            tr!(
                "Riscord は Fluxer の公式クライアントではありません。",
                "Riscord is not an official Fluxer client.",
                "Riscord 不是 Fluxer 的官方客户端。"
            )
        } else {
            tr!("Riscord は非公式のクライアントです。利用は Discord の利用規約に抵触する可能性があります。", "Riscord is an unofficial client. Using it may violate Discord's Terms of Service.", "Riscord 是非官方客户端。使用它可能违反 Discord 的服务条款。")
        };
        let width = if wide {
            z(720.0)
        } else {
            z((self.app.screen_w - 64.0).clamp(0.0, 420.0))
        };
        div()
            .id("login")
            .size_full()
            .bg(RAIL())
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .min_h_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .py(z(24.0))
                    .child(
                        div()
                            .bg(CHAT())
                            .rounded(z(8.0))
                            .p(z(32.0))
                            .w(width + z(64.0))
                            .flex()
                            .flex_col()
                            .child(self.login_service_switch(cx))
                            .child(card)
                            .child(div().mt(z(20.0)).text_center().child(text(
                                notice,
                                12.0,
                                FAINT(),
                            ))),
                    ),
            )
    }

    /// 左側: メールアドレスとパスワード（二段階認証のコード）
    fn login_form(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> Div {
        let a = &self.app;
        let busy = a.login.busy.is_some();
        let (title, sub) = if a.login.mfa_ticket.is_some() {
            (tr!("二段階認証", "Two-Factor Authentication", "两步验证"), tr!("認証アプリに表示されている6桁のコード、またはバックアップコードを入力してください。", "Enter the 6-digit code from your authenticator app, or a backup code.", "请输入身份验证器应用中显示的 6 位代码，或备用代码。"))
        } else {
            (
                tr!("おかえりなさい！", "Welcome back!", "欢迎回来！"),
                if a.login_fluxer() {
                    tr!(
                        "Fluxer のアカウントでログインします。",
                        "Log in with your Fluxer account.",
                        "使用你的 Fluxer 账号登录。"
                    )
                } else {
                    tr!(
                        "Discord のアカウントでログインします。",
                        "Log in with your Discord account.",
                        "使用你的 Discord 账号登录。"
                    )
                },
            )
        };
        let mut col = div().flex().flex_col().child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .text_center()
                .mb(z(20.0))
                .child(medium(title, 24.0, WHITE()))
                .child(text(sub, 15.0, MUTED()).mt(z(6.0))),
        );
        let remember = |label_text: &'static str, on: bool, cx: &mut Context<Self>| {
            div()
                .id("remember")
                .mt(z(8.0))
                .flex()
                .items_center()
                .gap(z(8.0))
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.app.remember = !this.app.remember;
                    cx.notify();
                }))
                .child(
                    div()
                        .size(z(18.0))
                        .rounded(z(4.0))
                        .border_1()
                        .border_color(BORDER())
                        .when(on, |d| d.bg(BLURPLE()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(on, |d| {
                            d.child(icon(gpui::assets::IconName::Check, 14.0, Color32::WHITE))
                        }),
                )
                .child(text(label_text, 15.0, MUTED()))
        };
        let button = |label_text: &'static str, enabled: bool, cx: &mut Context<Self>| {
            fill_button("login_btn", label_text, BLURPLE(), Color32::WHITE, enabled)
                .w_full()
                .h(z(44.0))
                .when(enabled, |b| {
                    b.on_click(cx.listener(|this, _, _, cx| this.login_submit(cx)))
                })
        };
        if a.login.mfa_ticket.is_some() {
            let ready = !busy && !a.login.mfa_code.trim().is_empty();
            col = col
                .child(label(tr!("認証コード", "Authentication code", "验证码")))
                .child(login_input(&self.inp.mfa, busy))
                .child(div().mt(z(20.0)).child(button(
                    if busy {
                        tr!("確認中…", "Checking…", "正在检查…")
                    } else {
                        tr!("ログイン", "Log In", "登录")
                    },
                    ready,
                    cx,
                )))
                .child(div().mt(z(8.0)).child(
                    link_text("back", tr!("最初に戻る", "Start over", "从头开始")).on_click(
                        cx.listener(|this, _, _, cx| {
                            let a = &mut this.app;
                            a.login.mfa_ticket = None;
                            a.login.mfa_code.clear();
                            a.login_error = None;
                            cx.notify();
                        }),
                    ),
                ));
        } else {
            let ready = !busy && !a.login.email.trim().is_empty() && !a.login.password.is_empty();
            let fluxer = a.login_fluxer();
            if fluxer {
                col = col.child(self.login_instance_row(busy, cx));
            }
            let sso_only = if fluxer { self.login_sso_only() } else { None };
            if let Some(name) = sso_only {
                // パスワードでは入れないサーバー: ブラウザでのログインだけを出す
                col = col
                    .child(text(
                        tr!(
                            "このサーバーは「{}」でログインします。ボタンを押すとブラウザが開くので、そこでログインしてください。終わると Riscord も自動でログインします。",
                            "This server uses \"{}\". The button opens your browser; log in there and Riscord logs in automatically.",
                            "此服务器使用「{}」登录。按下按钮会打开浏览器，在那里登录后 Riscord 会自动登录。",
                            name
                        ),
                        14.0,
                        MUTED(),
                    ))
                    .child(div().h(z(16.0)))
                    .child(match self.login_browser_button("sso_browser") {
                        Some(b) => b.into_any_element(),
                        // コードの期限が切れた: 作り直しはハンドオフの欄から
                        None if a.login.handoff.as_ref().is_some_and(|h| h.ended.is_some()) => {
                            text(
                                tr!(
                                    "ログイン用のコードの期限が切れました。「コードを作り直す」を押してください。",
                                    "The login code expired. Press \"Regenerate code\".",
                                    "登录代码已过期。请按「重新生成交接码」。"
                                ),
                                14.0,
                                MUTED(),
                            )
                            .into_any_element()
                        }
                        None => div()
                            .h(z(44.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(spinner(20.0))
                            .into_any_element(),
                    })
                    .child(remember(
                        tr!(
                            "このPCにログイン情報を保存する",
                            "Save login info on this PC",
                            "在这台电脑上保存登录信息"
                        ),
                        a.remember,
                        cx,
                    ));
                if let Some(n) = &a.login.notice {
                    col = col.child(text(n.clone(), 14.0, MUTED()).mt(z(10.0)));
                }
                if let Some(e) = &a.login_error {
                    col = col.child(text(e.clone(), 14.0, RED()).mt(z(10.0)));
                }
                return col;
            }
            col = col
                .child(label(if fluxer {
                    tr!("メールアドレス", "Email", "邮箱")
                } else {
                    tr!(
                        "メールアドレスまたは電話番号",
                        "Email or phone number",
                        "邮箱或手机号"
                    )
                }))
                .child(login_input(&self.inp.email, busy))
                .child(div().h(z(16.0)))
                .child(label(tr!("パスワード", "Password", "密码")))
                .child(login_input(&self.inp.password, busy))
                .child(remember(
                    tr!(
                        "このPCにログイン情報を保存する",
                        "Save login info on this PC",
                        "在这台电脑上保存登录信息"
                    ),
                    a.remember,
                    cx,
                ))
                .child(div().mt(z(16.0)).child(button(
                    if busy {
                        tr!("ログイン中…", "Logging in…", "正在登录…")
                    } else {
                        tr!("ログイン", "Log In", "登录")
                    },
                    ready,
                    cx,
                )));
        }

        if let Some(n) = &a.login.notice {
            col = col.child(text(n.clone(), 14.0, MUTED()).mt(z(10.0)));
        }
        if let Some(e) = &a.login_error {
            col = col.child(text(e.clone(), 14.0, RED()).mt(z(10.0)));
        }
        col
    }

    /// 上の「Discord / Fluxer」の切り替え
    fn login_service_switch(&mut self, cx: &mut Context<Self>) -> Div {
        let fluxer = self.app.login_fluxer();
        let busy = self.app.login.busy.is_some();
        let tab = |id: &'static str,
                   name: &'static str,
                   on: bool,
                   to_fluxer: bool,
                   cx: &mut Context<Self>| {
            div()
                .id(id)
                .px(z(16.0))
                .py(z(6.0))
                .rounded(z(6.0))
                .when(on, |d| d.bg(BLURPLE()))
                .when(!on && !busy, |d| {
                    d.cursor_pointer().hover(|s| s.bg(HOVER()))
                })
                .child(medium(
                    name,
                    14.0,
                    if on { Color32::WHITE } else { MUTED() },
                ))
                .when(!on && !busy, |d| {
                    d.on_click(cx.listener(move |this, _, _, cx| {
                        let a = &mut this.app;
                        a.login.fluxer = Some(to_fluxer);
                        // 途中まで進んだ二段階認証・承認待ちは別のサービスのものなので捨てる
                        a.login.mfa_ticket = None;
                        a.login.mfa_code.clear();
                        a.login.notice = None;
                        a.login_error = None;
                        cx.notify();
                    }))
                })
        };
        div().flex().justify_center().mb(z(20.0)).child(
            div()
                .flex()
                .gap(z(4.0))
                .p(z(4.0))
                .rounded(z(8.0))
                .bg(RAIL())
                .child(tab("svc_discord", "Discord", !fluxer, false, cx))
                .child(tab("svc_fluxer", "Fluxer", fluxer, true, cx)),
        )
    }

    /// Fluxer のサーバー（インスタンス）。ふだんは名前だけ出し、「変更」で入力欄を開く
    fn login_instance_row(&self, busy: bool, cx: &mut Context<Self>) -> Div {
        let a = &self.app;
        if a.login.show_instance {
            return div()
                .flex()
                .flex_col()
                .mb(z(16.0))
                .child(label(tr!(
                    "サーバー（自前の Fluxer なら変更）",
                    "Server (change it for a self-hosted Fluxer)",
                    "服务器（自建 Fluxer 时修改）"
                )))
                .child(login_input(&self.inp.instance, busy))
                .child(div().mt(z(6.0)).child(
                    link_text("instance_done", tr!("決定", "Done", "确定")).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.app.login.show_instance = false;
                            cx.notify();
                        },
                    )),
                ));
        }
        div()
            .flex()
            .items_center()
            .gap(z(6.0))
            .mb(z(16.0))
            .child(text(
                tr!(
                    "サーバー: {}",
                    "Server: {}",
                    "服务器：{}",
                    a.login_instance()
                ),
                13.0,
                MUTED(),
            ))
            .when(!busy, |d| {
                d.child(
                    link_text("instance_change", tr!("変更", "Change", "更改")).on_click(
                        cx.listener(|this, _, _, cx| {
                            let a = &mut this.app;
                            if a.login.instance.trim().is_empty() {
                                a.login.instance = a.login_instance();
                            }
                            a.login.show_instance = true;
                            cx.notify();
                        }),
                    ),
                )
            })
    }

    /// 右側: Discord は QR コード、Fluxer はハンドオフのコード
    fn login_side(&mut self, cx: &mut Context<Self>) -> Div {
        if self.app.login_fluxer() {
            self.login_handoff(cx)
        } else {
            self.login_qr(cx)
        }
    }

    /// Fluxer のハンドオフ: ログイン済みの Fluxer（Web 版・アプリ）でこのコードを承認してもらう
    fn login_handoff(&mut self, cx: &mut Context<Self>) -> Div {
        let h = self.app.login.handoff.as_ref();
        let code = h.and_then(|h| h.code.clone());
        let ended = h.and_then(|h| h.ended.clone());
        let restart = cx.listener(|this, _, _, cx| {
            let instance = this.app.login_instance();
            this.app.login.handoff = Some(HandoffSession::start(&this.app.waker, instance));
            cx.notify();
        });
        let shown: AnyElement = match &code {
            Some(c) => {
                // 6 文字ずつに分けて見せる（届くコードはふつう「XXXXXX-XXXXXX」）
                let (l, r) = match c.split_once('-') {
                    Some(p) => p,
                    None => c.split_at(c.len() / 2),
                };
                div()
                    .w_full()
                    .py(z(18.0))
                    .rounded(z(8.0))
                    .bg(RAIL())
                    .flex()
                    .justify_center()
                    .when(ended.is_some(), |d| d.opacity(0.4))
                    .child(div().font_family(mono_family()).child(medium(
                        format!("{l} {r}"),
                        22.0,
                        WHITE(),
                    )))
                    .into_any_element()
            }
            None => div()
                .w_full()
                .h(z(64.0))
                .rounded(z(8.0))
                .bg(RAIL())
                .flex()
                .items_center()
                .justify_center()
                .when(ended.is_none(), |d| d.child(spinner(24.0)))
                .into_any_element(),
        };
        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .text_center()
            .child(medium(
                tr!(
                    "ハンドオフでログイン",
                    "Log in with a handoff code",
                    "使用交接码登录"
                ),
                20.0,
                WHITE(),
            ))
            .child(div().h(z(14.0)))
            .child(shown)
            .child(div().h(z(14.0)));
        match ended {
            Some(msg) => {
                col = col.child(text(msg, 14.0, MUTED())).child(
                    small_button(
                        "handoff_restart",
                        tr!("コードを作り直す", "Regenerate code", "重新生成交接码"),
                    )
                    .mt(z(10.0))
                    .on_click(restart),
                );
            }
            None => {
                if let Some(b) = self.login_browser_button("handoff_browser") {
                    col = col.child(b).child(div().h(z(12.0))).child(text(
                        tr!(
                            "ボタンを押すとブラウザが開きます。ブラウザでログインして承認すると、Riscord も自動でログインします。ログイン済みの Fluxer でこのコードを入力して承認しても構いません。",
                            "The button opens your browser. Log in there and approve, and Riscord logs in too. You can also enter this code in Fluxer where you're already logged in.",
                            "按下按钮会打开浏览器。在浏览器中登录并批准后，Riscord 也会自动登录。也可以在已登录的 Fluxer 中输入此代码并批准。"
                        ),
                        14.0,
                        MUTED(),
                    ));
                } else {
                    col = col.child(text(tr!("ログイン済みの Fluxer（Web 版・アプリ）で、このコードを入力して承認してください。パスワードの入力はいりません。", "In Fluxer where you're already logged in (web or app), enter this code and approve it. No password needed.", "在已登录的 Fluxer（网页版或应用）中输入此代码并批准。无需输入密码。"), 14.0, MUTED()));
                }
            }
        }
        col
    }

    /// Fluxer: ブラウザでログインして、今のハンドオフのコードを承認してもらうボタン。
    /// SSO のサーバーでは提供元の名前で出す（例: Kairun Accounts でログイン）。コードがまだ無ければ None
    fn login_browser_button(&self, id: &'static str) -> Option<Stateful<Div>> {
        let h = self.app.login.handoff.as_ref()?;
        if h.ended.is_some() {
            return None;
        }
        let url = h.browser.clone()?;
        let label: SharedString = match &h.sso {
            Some(sso) => sso.label.clone().into(),
            None => tr!(
                "ブラウザでログイン",
                "Log in in the browser",
                "在浏览器中登录"
            )
            .into(),
        };
        Some(
            fill_button(id, label, BLURPLE(), Color32::WHITE, true)
                .w_full()
                .h(z(44.0))
                .on_click(move |_, _, cx| crate::app::open_link(cx, &url)),
        )
    }

    /// このサーバーは SSO でしかログインできない（パスワードの欄を出しても入れない）
    fn login_sso_only(&self) -> Option<String> {
        let h = self.app.login.handoff.as_ref()?;
        if h.instance != self.app.login_instance() {
            return None;
        }
        h.sso
            .as_ref()
            .filter(|s| s.enforced)
            .map(|s| s.label.clone())
    }

    /// 右側: QR コード（スマホの Discord アプリで読み取る）
    fn login_qr(&mut self, cx: &mut Context<Self>) -> Div {
        let qr = self.app.login.qr.as_ref();
        let qr_size = 176.0;
        let code: AnyElement = match qr {
            Some(QrSession {
                scanned: Some((name, avatar_url)),
                ended: None,
                ..
            }) => {
                // 読み取られたら、スマホでの承認を待つ間はそのアカウントを出す
                div()
                    .size(z(qr_size))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(avatar(avatar_url.as_deref(), 96.0, name, 48.0, BLURPLE()))
                    .into_any_element()
            }
            Some(QrSession {
                modules: Some((w, cells)),
                ended,
                ..
            }) => {
                let (w, cells, ended) = (*w, cells.clone(), ended.is_some());
                div()
                    .size(z(qr_size))
                    .relative()
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds: Bounds<Pixels>, _, window, _| {
                                window.paint_quad(fill(bounds, Hsla::white()).corner_radii(z(8.0)));
                                let quiet = z(8.0);
                                let cell = (bounds.size.width - quiet * 2.0) / w as f32;
                                for (i, &dark) in cells.iter().enumerate() {
                                    if dark {
                                        let (x, y) = ((i % w) as f32, (i / w) as f32);
                                        let o = bounds.origin
                                            + point(quiet + cell * x, quiet + cell * y);
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                o,
                                                gpui::size(cell + px(0.3), cell + px(0.3)),
                                            ),
                                            Hsla::black(),
                                        ));
                                    }
                                }
                            },
                        )
                        .size_full(),
                    )
                    // 真ん中にロゴ（誤り訂正の範囲に収まる大きさ）
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .size(z(36.0))
                                    .rounded(z(6.0))
                                    .bg(Color32::WHITE)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        div()
                                            .size(z(30.0))
                                            .rounded_full()
                                            .bg(BLURPLE())
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(logo(16.0, Color32::WHITE, BLURPLE())),
                                    ),
                            ),
                    )
                    .when(ended, |d| {
                        d.child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded(z(8.0))
                                .bg(Color32::from_black_alpha(200)),
                        )
                    })
                    .into_any_element()
            }
            _ => div()
                .size(z(qr_size))
                .rounded(z(8.0))
                .bg(RAIL())
                .flex()
                .items_center()
                .justify_center()
                .when(qr.is_none_or(|q| q.ended.is_none()), |d| {
                    d.child(spinner(28.0))
                })
                .into_any_element(),
        };
        let scanned = qr
            .and_then(|q| q.scanned.as_ref())
            .filter(|_| qr.is_some_and(|q| q.ended.is_none()))
            .map(|s| s.0.clone());
        let ended = qr.and_then(|q| q.ended.clone());
        let restart = cx.listener(|this, _, _, cx| {
            this.app.login.qr = Some(QrSession::start(&this.app.waker));
            cx.notify();
        });
        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .text_center()
            .child(code)
            .child(div().h(z(20.0)));
        match (scanned, ended) {
            (_, Some(msg)) => {
                col = col
                    .child(medium(
                        tr!(
                            "QRコードでログイン",
                            "Log in with QR Code",
                            "使用二维码登录"
                        ),
                        20.0,
                        WHITE(),
                    ))
                    .child(text(msg, 14.0, MUTED()).mt(z(6.0)))
                    .child(
                        small_button(
                            "qr_restart",
                            tr!(
                                "QR コードを作り直す",
                                "Regenerate QR code",
                                "重新生成二维码"
                            ),
                        )
                        .mt(z(10.0))
                        .on_click(restart),
                    );
            }
            (Some(name), None) => {
                col = col
                    .child(medium(tr!("スマホで確認してください", "Check your phone", "请在手机上确认"), 20.0, WHITE()))
                    .child(text(tr!("{name} としてログインします。スマホの Discord アプリで「はい、ログインします」を押してください。", "Logging in as {name}. Tap \"Yes, log me in\" in the Discord app on your phone.", "正在以 {name} 的身份登录。请在手机上的 Discord 应用中点击“是的，登录”。",), 14.0, MUTED()).mt(z(6.0)))
                    .child(div().mt(z(8.0)).child(link_text("qr_other", tr!("別のアカウントでログイン", "Log in with a different account", "使用其他账号登录")).on_click(restart)));
            }
            (None, None) => {
                col = col
                    .child(medium(tr!("QRコードでログイン", "Log in with QR Code", "使用二维码登录"), 20.0, WHITE()))
                    .child(text(tr!("Discord モバイルアプリでスキャンして、すぐにログインできます。パスワードの入力はいりません。", "Scan this with the Discord mobile app to log in instantly. No password needed.", "用 Discord 手机应用扫描即可立即登录，无需输入密码。"), 14.0, MUTED()).mt(z(6.0)));
            }
        }
        col
    }
}
