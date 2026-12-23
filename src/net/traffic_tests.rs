//! 通信量と安全性のテスト。モックの HTTP・Gateway と仮想時間だけを使い、Discord にはつながない
use super::mock::{gateway, http, reply, Behave, Gateway, Http, Reply};
use super::*;

const MIN: Duration = Duration::from_secs(60);

// ---- 接続の仕方（修正前の版で測るときは、ここだけ差し替える） ----
struct Rig {
    api: Api,
    events: std::sync::mpsc::Receiver<Event>,
    tx: Tx,
}
fn rig(http: &Http) -> Rig {
    rig_on(http, Arc::default())
}
fn rig_on(http: &Http, account: Arc<limiter::Account>) -> Rig {
    let (sender, events) = std::sync::mpsc::channel();
    let tx = Tx {
        tx: sender,
        ctx: crate::wake::Waker::default(),
    };
    let api = Api {
        base: http.base.as_str().into(),
        cdn: Default::default(),
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        token: "secret-token".into(),
        roles: Default::default(),
        guild_perms: Default::default(),
        limits: Arc::new(ApiLimits {
            account,
            guilds: Some(Arc::default()),
            warn: Some(tx.clone()),
            ..Default::default()
        }),
    };
    Rig { api, events, tx }
}
fn connect(g: &Gateway, rig: &Rig) -> (UnboundedSender<Value>, tokio::task::JoinHandle<()>) {
    connect_locked(g, rig, None)
}
fn connect_locked(
    g: &Gateway,
    rig: &Rig,
    locks: Option<std::path::PathBuf>,
) -> (UnboundedSender<Value>, tokio::task::JoinHandle<()>) {
    let (out, commands) = unbounded_channel();
    // 受け手を残しておかなくても、送るのに失敗するだけ
    let (voice, _) = unbounded_channel();
    let status = Arc::new(Mutex::new(MyPresence {
        status: "online".into(),
        activity: false,
    }));
    let target = GatewayTarget {
        url: g.url.clone(),
        fluxer: false,
        token: "secret-token".into(),
        user_id: "9".into(),
        locks,
    };
    let task = tokio::spawn(gateway_loop(
        target,
        rig.api.limits.clone(),
        rig.tx.clone(),
        commands,
        status,
        voice,
    ));
    (out, task)
}
// ---- ここまで ----

/// 仮想時間は一瞬で進むので、手元のソケットの中身が本当に届くまで待つ
async fn settle() {
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(20));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}
async fn ok() -> Http {
    http(|_, _| reply(200, "[]")).await
}
fn measure(name: &str, n: usize) {
    println!("MEASURE {name}: {n}");
}

/// 起動してサーバーを 1 つ開き、30 分何もしない
#[tokio::test(start_paused = true)]
async fn idle_for_30_minutes_only_sends_heartbeats() {
    let (h, g) = (ok().await, gateway(|_| Behave::default()).await);
    let r = rig(&h);
    let (_out, _task) = connect(&g, &r);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let _ = load_guild_channels(&r.api, &r.tx, "9", "1".into()).await;
    let started = h.count();
    tokio::time::sleep(30 * MIN).await;
    measure("idle30 open-guild REST", started);
    measure("idle30 REST after start", h.count() - started);
    measure("idle30 gateway sends", g.sent());
    assert_eq!(h.count(), started, "放っておいても REST は増えない");
    assert_eq!((g.connected(), g.ops(2)), (1, 1));
    // 41.25 秒ごとのハートビートと identify だけ
    assert!(g.sent() <= 45, "{}", g.sent());
}

/// RESUME を送るたびに切られる。短い間隔でつなぎ直し続けない
#[tokio::test(start_paused = true)]
async fn failing_resumes_back_off() {
    let h = ok().await;
    let g = gateway(|n| Behave {
        ready: n == 0,
        close_after: Some(Duration::from_millis(100)),
        ..Default::default()
    })
    .await;
    let r = rig(&h);
    let (_out, _task) = connect(&g, &r);
    tokio::time::sleep(30 * MIN).await;
    measure("resume-flap connections in 30min", g.connected());
    measure("resume-flap identifies in 30min", g.ops(2));
    assert!(g.connected() < 40, "{}", g.connected());
}

/// つながるたびにすぐ切られ、再開もできない
#[tokio::test(start_paused = true)]
async fn lost_sessions_do_not_identify_in_a_loop() {
    let h = ok().await;
    let g = gateway(|_| Behave {
        close_after: Some(Duration::from_millis(100)),
        close_code: 4009,
        ..Default::default()
    })
    .await;
    let r = rig(&h);
    let (_out, _task) = connect(&g, &r);
    tokio::time::sleep(60 * MIN).await;
    measure("session-lost identifies in 60min", g.ops(2));
    assert!(g.ops(2) <= 30, "{}", g.ops(2));
}

/// 5 分待てと言われたあとも、利用者が操作を続ける
#[tokio::test(start_paused = true)]
async fn a_long_retry_after_is_kept_for_later_requests() {
    let h =
        http(|_, _| reply(429, r#"{"retry_after":300,"global":false}"#).header("Retry-After", 300))
            .await;
    let r = rig(&h);
    for i in 0..20 {
        let path = format!("/channels/1/messages?before={i}");
        assert!(r.api.get::<Value>(&path).await.is_err());
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    measure("long 429: requests during Retry-After", h.count());
    assert_eq!(h.count(), 1);
}

/// 同じ読み込みが同時に 10 件
#[tokio::test(start_paused = true)]
async fn identical_gets_are_merged() {
    let h = http(|_, _| reply(200, "[]").after(Duration::from_millis(200))).await;
    let r = rig(&h);
    let all = (0..10).map(|_| r.api.get::<Value>("/channels/1/messages?limit=50"));
    let all = futures_util::future::join_all(all).await;
    assert!(all.iter().all(|r| r.is_ok()));
    measure("10 identical GETs", h.count());
    assert_eq!(h.count(), 1);
}

/// 3 つのチャンネルを 0.1 秒おきに 30 回切り替える
#[tokio::test(start_paused = true)]
async fn quick_channel_switching() {
    let h = http(|_, _| reply(200, "[]").after(Duration::from_millis(400))).await;
    let r = rig(&h);
    let mut tasks = Vec::new();
    for i in 0..30 {
        let api = r.api.clone();
        tasks.push(tokio::spawn(async move {
            api.get::<Value>(&format!("/channels/{}/messages?limit=50", i % 3))
                .await
                .is_ok()
        }));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for t in tasks {
        assert!(t.await.unwrap());
    }
    measure("30 quick switches over 3 channels", h.count());
    assert!(h.count() <= 24, "{}", h.count());
}

/// 同じ見え方・同じ購読を 10 回ずつ送る
#[tokio::test(start_paused = true)]
async fn unchanged_presence_and_subscriptions_are_not_resent() {
    let (h, g) = (ok().await, gateway(|_| Behave::default()).await);
    let r = rig(&h);
    let (out, _task) = connect(&g, &r);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let presence = |status: &str| {
        presence_payload(&MyPresence {
            status: status.into(),
            activity: false,
        })
    };
    for _ in 0..10 {
        out.send(presence("online")).unwrap();
        out.send(member_subscription("1", "10", &[[0, 99]]))
            .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    settle().await;
    measure("10 same presence", g.ops(3));
    measure("10 same subscription", g.ops(37));
    assert_eq!((g.ops(3), g.ops(37)), (0, 1));
    out.send(presence("idle")).unwrap();
    out.send(member_subscription("1", "11", &[[0, 99]]))
        .unwrap();
    settle().await;
    assert_eq!((g.ops(3), g.ops(37)), (1, 2), "変わったものは送る");
}

// ==== ここから下は修正後の版だけ ====

/// 429 が続いても、送り直しは決まった回数だけで、毎回 Retry-After を守る
#[tokio::test(start_paused = true)]
async fn repeated_429_is_retried_a_bounded_number_of_times() {
    let h = http(|_, _| reply(429, r#"{"retry_after":1.5}"#).header("Retry-After", 2)).await;
    let r = rig(&h);
    let e = r.api.get::<Value>("/users/@me").await.unwrap_err();
    assert!(matches!(e.downcast_ref(), Some(ApiError::RateLimited(_))));
    let seen = h.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    for w in seen.windows(2) {
        assert!(w[1].at - w[0].at >= Duration::from_secs(2), "長い方を守る");
    }
}

#[tokio::test(start_paused = true)]
async fn a_global_limit_holds_every_route_even_after_logging_in_again() {
    let h = http(|_, n| match n {
        0 => reply(429, r#"{"retry_after":20,"global":true}"#).header("X-RateLimit-Global", "true"),
        _ => reply(200, "[]"),
    })
    .await;
    let r = rig(&h);
    let start = tokio::time::Instant::now();
    let again = rig_on(&h, r.api.limits.account.clone());
    let (a, b) = tokio::join!(r.api.get::<Value>("/users/@me/guilds"), async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        again.api.get::<Value>("/channels/1/messages").await
    });
    assert!(a.is_ok() && b.is_ok());
    let seen = h.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(seen[1..]
        .iter()
        .all(|s| s.at - start >= Duration::from_secs(20)));
}

/// 残り回数が 0 になったら 429 を受ける前に待つ。別のチャンネルは待たせない
#[tokio::test(start_paused = true)]
async fn buckets_are_tracked_per_channel_and_never_overrun() {
    let used = Arc::new(Mutex::new(
        HashMap::<String, (tokio::time::Instant, u32)>::new(),
    ));
    let state = used.clone();
    let h = http(move |s, _| {
        let now = tokio::time::Instant::now();
        let channel = s.line.split('/').nth(2).unwrap().to_owned();
        let mut state = state.lock().unwrap();
        let e = state.entry(channel).or_insert((now, 0));
        if now - e.0 >= Duration::from_secs(5) {
            *e = (now, 0);
        }
        e.1 += 1;
        let after = (Duration::from_secs(5) - (now - e.0)).as_secs_f64();
        if e.1 > 5 {
            return reply(429, &format!(r#"{{"retry_after":{after}}}"#));
        }
        reply(200, "{}")
            .header("X-RateLimit-Bucket", "abcd")
            .header("X-RateLimit-Limit", 5)
            .header("X-RateLimit-Remaining", 5 - e.1)
            .header("X-RateLimit-Reset-After", after)
    })
    .await;
    let r = rig(&h);
    let start = tokio::time::Instant::now();
    let post = |c: u32, i: u32| {
        let api = r.api.clone();
        async move {
            let path = format!("/channels/{c}/messages/{i}/ack");
            api.post(&path, &json!({})).await.unwrap();
            tokio::time::Instant::now()
        }
    };
    let (a, b) = tokio::join!(
        futures_util::future::join_all((0..20).map(|i| post(1, i))),
        async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            post(2, 0).await
        }
    );
    assert_eq!(h.count(), 21, "429 を 1 度も踏まない");
    assert!(*a.last().unwrap() - start >= Duration::from_secs(15));
    assert!(
        b - start < Duration::from_secs(3),
        "別のチャンネルは待たない"
    );
}

/// 401: ほかの通信も止め、本当に無効かを 1 度だけ確かめて知らせる
#[tokio::test(start_paused = true)]
async fn an_invalid_token_stops_everything() {
    let h = http(|_, _| reply(401, r#"{"message":"401: Unauthorized","code":0}"#)).await;
    let r = rig(&h);
    assert!(is_unauthorized(
        &r.api.get::<Value>("/users/@me/guilds").await.unwrap_err()
    ));
    for i in 0..50 {
        let path = format!("/channels/{i}/messages");
        assert!(is_unauthorized(
            &r.api.get::<Value>(&path).await.unwrap_err()
        ));
        assert!(r.api.post(&path, &json!({})).await.is_err());
    }
    assert_eq!(h.count(), 2);
    let failed = r
        .events
        .try_iter()
        .filter(|e| matches!(e, Event::AuthFailed));
    assert_eq!(failed.count(), 1);
}

/// 操作 1 つだけの 401 では、ログアウトさせない
#[tokio::test(start_paused = true)]
async fn a_401_with_a_working_token_does_not_log_out() {
    let h = http(|s, _| match s.line.as_str() {
        "GET /odd" => reply(401, "{}"),
        _ => reply(200, "{}"),
    })
    .await;
    let r = rig(&h);
    assert!(!is_unauthorized(
        &r.api.get::<Value>("/odd").await.unwrap_err()
    ));
    r.api.get::<Value>("/users/@me/guilds").await.unwrap();
    assert!(r.events.try_recv().is_err());
}

/// 403 は送り直さない。断られ続けたら全部止めて知らせる
#[tokio::test(start_paused = true)]
async fn forbidden_requests_are_not_retried_and_a_flood_is_paused() {
    let h = http(|_, _| reply(403, r#"{"code":50013,"message":"Missing Permissions"}"#)).await;
    let r = rig(&h);
    assert!(is_forbidden(
        &r.api.get::<Value>("/channels/0/pins").await.unwrap_err()
    ));
    tokio::time::sleep(MIN).await;
    assert_eq!(h.count(), 1);
    for i in 1..500 {
        let _ = r.api.get::<Value>(&format!("/channels/{i}/pins")).await;
    }
    assert_eq!(h.count(), 100);
    let warned = r
        .events
        .try_iter()
        .filter(|e| matches!(e, Event::AccountWarning(_)));
    assert_eq!(warned.count(), 1);
    tokio::time::sleep(11 * MIN).await;
    let _ = r.api.get::<Value>("/channels/1/pins").await;
    assert_eq!(h.count(), 101, "しばらくすると元に戻る");
}

/// 待てる数には上限がある
#[tokio::test(start_paused = true)]
async fn the_queue_is_bounded() {
    let h = http(|_, _| reply(200, "{}").after(Duration::from_secs(5))).await;
    let r = rig(&h);
    let all = (0..300).map(|i| {
        let api = r.api.clone();
        async move { api.post(&format!("/channels/{i}/typing"), &json!({})).await }
    });
    let all = futures_util::future::join_all(all).await;
    let busy = |r: &Result<()>| {
        r.as_ref()
            .is_err_and(|e| matches!(e.downcast_ref(), Some(ApiError::Busy)))
    };
    assert!(all.iter().filter(|r| busy(r)).count() >= 190);
    assert!(h.count() <= 110, "{}", h.count());
    let s = r.api.limits.account.snapshot();
    assert_eq!((s.pending, s.active), (0, 0), "枠を返し忘れない");
}

/// 結果が分からない書き込みは自動では送り直さない。利用者が送り直すと、同じ nonce になる
#[tokio::test(start_paused = true)]
async fn an_unknown_result_is_not_resent_and_reuses_its_nonce() {
    // 2 通目までは受け取ってから応答せずに切る
    let h = http(|_, n| {
        if n < 2 {
            reply(0, "")
        } else {
            reply(200, "{}")
        }
    })
    .await;
    let r = rig(&h);
    let send = |text: &str| {
        r.api
            .send_message(7, "1", json!({"content": text}), None, true)
    };
    let e = send("a").await.unwrap_err();
    assert!(compose_reject_reason(&e).is_none(), "届いたか分からない");
    tokio::time::sleep(MIN).await;
    assert_eq!(h.count(), 1);
    assert!(send("a").await.is_err());
    send("a").await.unwrap();
    // 届いたあとの同じ文は、わざと続けて送ったもの
    send("a").await.unwrap();
    send("b").await.unwrap();
    let seen = h.seen.lock().unwrap();
    let nonces: Vec<_> = seen.iter().map(|s| s.body["nonce"].clone()).collect();
    assert!(nonces[0] == nonces[1] && nonces[1] == nonces[2]);
    assert_eq!(
        HashSet::<String>::from_iter(nonces.iter().map(|n| n.to_string())).len(),
        3
    );
    assert!(seen.iter().all(|s| s.body["enforce_nonce"] == true));
}

/// 応答は届かなかったが、ゲートウェイから自分の送信が届いた
#[tokio::test(start_paused = true)]
async fn a_gateway_echo_confirms_an_unknown_send() {
    let h = http(|_, _| reply(0, "")).await;
    let r = rig(&h);
    assert!(r
        .api
        .send_message(7, "1", json!({"content": "a"}), None, true)
        .await
        .is_err());
    let nonce = h.seen.lock().unwrap()[0].body["nonce"].clone();
    let limits = &r.api.limits;
    let echo = |nonce: Value| json!({"channel_id": "1", "nonce": nonce}).to_string();
    assert_eq!(limits.confirm_sent(&echo(json!("77"))), None);
    assert_eq!(
        limits.confirm_sent(&echo(nonce.clone())),
        Some(("1".into(), 7))
    );
    assert_eq!(limits.confirm_sent(&echo(nonce)), None);
}

/// ACK が来ない接続は 2 周期で捨て、1 本だけつなぎ直して再開する
#[tokio::test(start_paused = true)]
async fn a_missing_heartbeat_ack_resumes_once() {
    let h = ok().await;
    let g = gateway(|n| Behave {
        ack: n > 0,
        ..Default::default()
    })
    .await;
    let r = rig(&h);
    let (_out, _task) = connect(&g, &r);
    tokio::time::sleep(10 * MIN).await;
    assert_eq!((g.connected(), g.ops(2), g.ops(6)), (2, 1, 1));
    assert_eq!(g.most.lock().unwrap().1, 1, "2 本同時にはつながない");
    let seen = g.seen.lock().unwrap();
    let beats = seen.iter().filter(|(n, _, v)| *n == 0 && v["op"] == 1);
    assert_eq!(beats.count(), 1, "ACK のないまま打ち続けない");
}

/// 再開を断られたら、待ってから 1 度だけ identify する
#[tokio::test(start_paused = true)]
async fn an_invalid_session_identifies_once() {
    let h = ok().await;
    let g = gateway(|n| Behave {
        close_after: (n == 0).then_some(Duration::from_secs(1)),
        invalid: true,
        ..Default::default()
    })
    .await;
    let r = rig(&h);
    let (_out, _task) = connect(&g, &r);
    tokio::time::sleep(10 * MIN).await;
    assert_eq!((g.connected(), g.ops(2), g.ops(6)), (3, 2, 1));
}

/// 認証の失敗では、つなぎ直さない
#[tokio::test(start_paused = true)]
async fn fatal_close_codes_stop_reconnecting() {
    let h = ok().await;
    let g = gateway(|_| Behave {
        close_after: Some(Duration::ZERO),
        close_code: 4004,
        ready: false,
        ..Default::default()
    })
    .await;
    let r = rig(&h);
    let (_out, task) = connect(&g, &r);
    tokio::time::sleep(30 * MIN).await;
    assert!(task.is_finished());
    assert_eq!(g.connected(), 1);
    assert_eq!(r.api.limits.account.snapshot().stops.len(), 1);
}

/// 送りすぎで切られたら（4008）、1 分以上待つ
#[tokio::test(start_paused = true)]
async fn a_rate_limited_gateway_waits_a_minute() {
    let h = ok().await;
    let g = gateway(|n| Behave {
        close_after: (n == 0).then_some(Duration::from_secs(1)),
        close_code: 4008,
        ..Default::default()
    })
    .await;
    let r = rig(&h);
    let (_out, _task) = connect(&g, &r);
    tokio::time::sleep(5 * MIN).await;
    let c = g.connections.lock().unwrap();
    assert_eq!(c.len(), 2);
    assert!(c[1] - c[0] >= MIN);
}

/// 切断と復帰を 20 回繰り返しても、毎回 1 本だけで再開する
#[tokio::test(start_paused = true)]
async fn flapping_networks_keep_one_connection() {
    let h = ok().await;
    let g = gateway(|n| Behave {
        close_after: (n < 20).then_some(Duration::from_secs(90)),
        ..Default::default()
    })
    .await;
    let r = rig(&h);
    let (_out, _task) = connect(&g, &r);
    tokio::time::sleep(60 * MIN).await;
    assert_eq!((g.connected(), g.ops(2), g.ops(6)), (21, 1, 20));
    assert_eq!(g.most.lock().unwrap().1, 1);
    assert_eq!(h.count(), 0, "再開では REST を使わない");
}

/// 同じアカウントの画面が 2 つあっても、接続は 1 本。片方を閉じたら、もう片方がつなぐ
#[tokio::test(start_paused = true)]
async fn two_windows_share_one_connection_and_limits() {
    let (h, g) = (ok().await, gateway(|_| Behave::default()).await);
    let a = rig(&h);
    let b = rig_on(&h, a.api.limits.account.clone());
    let (out_a, task_a) = connect(&g, &a);
    let (_out_b, _task_b) = connect(&g, &b);
    tokio::time::sleep(10 * MIN).await;
    assert_eq!(g.connected(), 1);
    out_a.send(crate::gateway::close_command()).unwrap();
    task_a.await.unwrap();
    tokio::time::sleep(MIN).await;
    assert_eq!((g.connected(), g.most.lock().unwrap().1), (2, 1));
    // 同じ読み込みも、画面をまたいで 1 回にする
    let (x, y) = tokio::join!(a.api.get::<Value>("/x"), b.api.get::<Value>("/x"));
    assert!(x.is_ok() && y.is_ok());
    assert_eq!(h.count(), 1);
}

/// スリープ明け: すぐ 1 度だけ確かめ、生きていればそのまま使う
#[tokio::test(start_paused = true)]
async fn waking_up_checks_the_connection_without_reconnecting() {
    let (h, g) = (ok().await, gateway(|_| Behave::default()).await);
    let r = rig(&h);
    let (_out, _task) = connect(&g, &r);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(g.ops(1), 0);
    crate::gateway::SLEPT.with(|s| s.set(Duration::from_secs(3600)));
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(g.ops(1), 1);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!((g.connected(), g.ops(1), h.count()), (1, 1, 0));
}

/// スリープの間に切れていた: 1 度だけつなぎ直して再開し、VC などの古い操作は送らない
#[tokio::test(start_paused = true)]
async fn waking_up_to_a_dead_connection_resumes_once() {
    let h = ok().await;
    let g = gateway(|n| Behave {
        ack: n > 0,
        ..Default::default()
    })
    .await;
    let r = rig(&h);
    let (_out, _task) = connect(&g, &r);
    tokio::time::sleep(Duration::from_secs(10)).await;
    crate::gateway::SLEPT.with(|s| s.set(Duration::from_secs(3600)));
    tokio::time::sleep(Duration::from_secs(25)).await;
    assert_eq!((g.connected(), g.ops(2), g.ops(6)), (2, 1, 1));
}

/// 名乗るのは自分の名前だけ
#[tokio::test(start_paused = true)]
async fn we_identify_ourselves_honestly() {
    let (h, g) = (ok().await, gateway(|_| Behave::default()).await);
    let r = rig(&h);
    let (_out, _task) = connect(&g, &r);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let seen = g.seen.lock().unwrap();
    assert_eq!(seen[0].2["d"]["properties"]["browser"], "Riscord");
    assert!(crate::login::USER_AGENT.starts_with("Riscord/"));
}

/// 統計は件数だけで、ID・トークン・本文を持たず、種類が増えても大きくならない
#[tokio::test(start_paused = true)]
async fn statistics_hold_no_identifiers_and_stay_small() {
    let h: Http = http(|_, _| -> Reply { reply(200, "{}") }).await;
    let r = rig(&h);
    let path = "/channels/123456789012345678/messages";
    r.api
        .post(path, &json!({"content": "himitsu"}))
        .await
        .unwrap();
    let account = &r.api.limits.account;
    for i in 0..1000 {
        account.stats.plugin_send(&format!("p{i}"));
    }
    let s = account.snapshot();
    assert_eq!((s.rest_per_minute, s.endpoints[0].1), (1, 1));
    assert_eq!(s.endpoints[0].0, "POST /channels/:id/messages");
    let shown = format!("{s:?}");
    for secret in ["123456789012345678", "himitsu", "secret-token"] {
        assert!(!shown.contains(secret));
    }
    assert!(s.plugins.len() <= 65);
    tokio::time::sleep(2 * MIN).await;
    assert_eq!(account.snapshot().rest_per_minute, 0);
}

/// ログインを待つ間にたまった送信は送らず、読み込みだけを残す
#[tokio::test]
async fn writes_queued_while_connecting_are_returned_not_sent() {
    let r = rig(&ok().await);
    let send = Cmd::Send {
        id: 7,
        channel_id: "1".into(),
        content: "a".into(),
        reply_to: None,
        files: Vec::new(),
        extra: Default::default(),
    };
    assert!(drop_write(send, &r.tx).is_none());
    assert!(matches!(
        r.events.try_recv(),
        Ok(Event::ComposeRejected { .. })
    ));
    assert!(matches!(
        r.events.try_recv(),
        Ok(Event::ComposeResult {
            result: Err(()),
            ..
        })
    ));
    let typing = Cmd::Api {
        id: 1,
        call: ApiCall::Typing("1".into()),
    };
    assert!(drop_write(typing, &r.tx).is_none());
    assert!(drop_write(Cmd::LoadMessages("1".into()), &r.tx).is_some());
}

/// 応答が来る前にゲートウェイから届いたら、応答が失敗しても送信済みにする。
/// そのあとの同じ文は、わざと続けて送ったものとして別に送る
#[tokio::test(start_paused = true)]
async fn an_echo_before_the_response_counts_as_sent() {
    let h = http(|_, _| reply(0, "").after(Duration::from_secs(5))).await;
    let r = rig(&h);
    for n in 0..2 {
        let send = r
            .api
            .send_message(7, "1", json!({"content": "a"}), None, true);
        let echo = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let nonce = h.seen.lock().unwrap()[n].body["nonce"].clone();
            let echo = json!({"channel_id": "1", "nonce": nonce}).to_string();
            assert_eq!(r.api.limits.confirm_sent(&echo), None);
        };
        assert!(tokio::join!(send, echo).0.unwrap().is_empty());
    }
    let seen = h.seen.lock().unwrap();
    assert_ne!(seen[0].body["nonce"], seen[1].body["nonce"]);
    assert!(r.api.limits.unsure.lock().unwrap().is_empty());
}

/// 投票なども、結果が分からないまま作り直したら同じ nonce になる
#[tokio::test(start_paused = true)]
async fn polls_are_not_posted_twice() {
    let h = http(|_, n| reply(if n == 0 { 0 } else { 200 }, "{}")).await;
    let r = rig(&h);
    let call = ApiCall::SendMessage {
        channel_id: "1".into(),
        body: json!({"poll": {}}),
    };
    assert!(r.api.call(&call).await.is_err());
    r.api.call(&call).await.unwrap();
    let seen = h.seen.lock().unwrap();
    assert!(seen[0].body["nonce"].is_string());
    assert_eq!(seen[0].body["nonce"], seen[1].body["nonce"]);
}

/// Cloudflare の遮断は、Retry-After が 10 分より長ければそれに従う
#[tokio::test(start_paused = true)]
async fn a_block_lasts_as_long_as_it_says() {
    let h = http(|_, _| reply(429, "<html>").header("Retry-After", 3600)).await;
    let r = rig(&h);
    for _ in 0..59 {
        assert!(r.api.get::<Value>("/users/@me").await.is_err());
        tokio::time::sleep(MIN).await;
    }
    assert_eq!(h.count(), 1);
}

/// 送信を制限されたら送信を止め、既読や入力中も送らない。読み込みは続けられる
#[tokio::test(start_paused = true)]
async fn a_limited_account_stops_sending_and_automatic_traffic() {
    let h = http(|s, _| match s.line.as_str() {
        "POST /channels/1/messages" => reply(403, r#"{"code":40004}"#),
        _ => reply(200, "{}"),
    })
    .await;
    let r = rig(&h);
    for _ in 0..3 {
        assert!(r
            .api
            .post("/channels/1/messages", &json!({}))
            .await
            .is_err());
        assert!(r.api.post("/channels/2/typing", &json!({})).await.is_err());
        let ack = r.api.post("/channels/2/messages/3/ack", &json!({})).await;
        assert!(ack.is_err());
    }
    assert_eq!(h.count(), 1);
    r.api.get::<Value>("/channels/1/messages").await.unwrap();
    let warned = r
        .events
        .try_iter()
        .filter(|e| matches!(e, Event::AccountWarning(_)));
    assert_eq!(warned.count(), 1);
}

/// 低速モードでは、待って勝手に送らずに理由を伝える
#[tokio::test(start_paused = true)]
async fn slow_mode_is_explained_and_not_sent_later() {
    let h = http(|_, _| reply(429, r#"{"code":20016,"retry_after":5}"#)).await;
    let r = rig(&h);
    let e = r.api.post("/channels/1/messages", &json!({})).await;
    assert!(compose_reject_reason(&e.unwrap_err())
        .unwrap()
        .contains("低速モード"));
    tokio::time::sleep(MIN).await;
    assert_eq!(h.count(), 1);
}

/// 401 を確かめている間に頼まれた正常な操作は、失敗させずに待たせる
#[tokio::test(start_paused = true)]
async fn requests_wait_while_a_401_is_confirmed() {
    let h = http(|s, _| match s.line.as_str() {
        "PATCH /users/@me" => reply(401, "{}"),
        "GET /users/@me" => reply(200, "{}").after(Duration::from_secs(3)),
        _ => reply(200, "{}"),
    })
    .await;
    let r = rig(&h);
    let (odd, fine) = tokio::join!(
        r.api.request(reqwest::Method::PATCH, "/users/@me", None),
        async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            r.api.get::<Value>("/channels/1/messages").await
        }
    );
    assert!(!is_unauthorized(&odd.unwrap_err()));
    fine.unwrap();
    assert!(r.events.try_recv().is_err());
}

/// Retry-After が読めない・おかしいときは 60 秒、長すぎるときは 24 時間とみなす
#[tokio::test(start_paused = true)]
async fn odd_retry_after_values_are_handled() {
    for (body, secs) in [
        ("{}", 60),
        (r#"{"retry_after":-1}"#, 60),
        (r#"{"retry_after":"bad"}"#, 60),
        (r#"{"retry_after":1e100}"#, 86_400),
    ] {
        let h = http(move |_, _| reply(429, body)).await;
        let r = rig(&h);
        let start = tokio::time::Instant::now();
        let e = r.api.get::<Value>("/x/y").await.unwrap_err();
        let Some(ApiError::RateLimited(wait)) = e.downcast_ref() else {
            panic!("{e}")
        };
        let until = start.elapsed() + *wait;
        assert!(
            (secs - 5..=secs * 2 + 5).contains(&until.as_secs()),
            "{body} {until:?}"
        );
    }
}

/// 切れかけの接続に書いた状態の変更は、再開したら送り直す
#[tokio::test(start_paused = true)]
async fn a_status_lost_with_the_connection_is_sent_again() {
    let h = ok().await;
    let g = gateway(|n| Behave {
        ack: n > 0,
        ..Default::default()
    })
    .await;
    let r = rig(&h);
    let (out, _task) = connect(&g, &r);
    tokio::time::sleep(Duration::from_secs(5)).await;
    let me = MyPresence {
        status: "invisible".into(),
        activity: false,
    };
    out.send(presence_payload(&me)).unwrap();
    tokio::time::sleep(5 * MIN).await;
    let seen = g.seen.lock().unwrap();
    let sent = seen
        .iter()
        .filter(|(_, _, v)| v["op"] == 3)
        .map(|(n, ..)| *n);
    assert_eq!(
        sent.collect::<Vec<_>>(),
        [0, 1],
        "新しい接続でも 1 度だけ送る"
    );
}

/// 別のプロセス（別の Account）でも、同じアカウントなら 1 本だけつなぐ
#[tokio::test(start_paused = true)]
async fn separate_processes_share_one_connection() {
    let dir = std::env::temp_dir().join(format!("riscord-locks-{}", nonce()));
    let (h, g) = (ok().await, gateway(|_| Behave::default()).await);
    let (a, b) = (rig(&h), rig(&h));
    let (out, first) = connect_locked(&g, &a, Some(dir.clone()));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (_out, _second) = connect_locked(&g, &b, Some(dir.clone()));
    tokio::time::sleep(5 * MIN).await;
    assert_eq!(g.connected(), 1);
    assert!(b.events.try_iter().any(|e| matches!(e, Event::Status(_))));
    out.send(crate::gateway::close_command()).unwrap();
    first.await.unwrap();
    tokio::time::sleep(MIN).await;
    assert_eq!((g.connected(), g.most.lock().unwrap().1), (2, 1));
    let _ = std::fs::remove_dir_all(dir);
}

/// 本物の起動の流れ（run）で 30 分。人の発言が届き続けても REST は増えない
#[tokio::test(start_paused = true)]
async fn the_real_startup_stays_quiet_for_30_minutes() {
    let h = http(|s, _| match s.line.as_str() {
        "GET /users/@me" => reply(200, r#"{"id":"9","username":"a"}"#),
        _ => reply(200, "[]"),
    })
    .await;
    let g = gateway(|_| Behave {
        chatter: Some(Duration::from_secs(20)),
        ..Default::default()
    })
    .await;
    crate::service::MOCK.with(|m| *m.borrow_mut() = Some((h.base.clone(), g.url.clone())));
    let start = |n: u32| {
        let (sender, events) = std::sync::mpsc::channel();
        let tx = Tx {
            tx: sender,
            ctx: crate::wake::Waker::default(),
        };
        let (cmd, commands) = unbounded_channel();
        let log = std::env::temp_dir().join(format!("riscord-idle-{n}-{}", nonce()));
        let task = tokio::spawn(run(
            "idle-test-token".into(),
            crate::service::Service::Discord,
            MyPresence {
                status: "online".into(),
                activity: false,
            },
            tx,
            commands,
            Default::default(),
            Arc::new(request_log::RequestLog::new(log.clone())),
            limiter::for_token("idle-test-token"),
        ));
        (cmd, events, task, log)
    };
    let (cmd, events, task, log) = start(1);
    tokio::time::sleep(Duration::from_secs(10)).await;
    settle().await;
    let started = h.count();
    let lines: Vec<_> = h
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.line.clone())
        .collect();
    assert!(started <= 4, "{lines:?}");
    tokio::time::sleep(30 * MIN).await;
    settle().await;
    let messages = events
        .try_iter()
        .filter(|e| matches!(e, Event::MessageCreate(_)));
    assert!(messages.count() >= 80, "発言は届いている");
    assert_eq!(h.count(), started);
    assert_eq!((g.connected(), g.ops(2)), (1, 1));
    assert!(h
        .seen
        .lock()
        .unwrap()
        .iter()
        .all(|s| s.agent.starts_with("riscord/")));
    // ログインし直しても、同時に 2 本はつながない
    let (cmd2, _events, task2, log2) = start(2);
    tokio::time::sleep(MIN).await;
    assert_eq!(g.connected(), 1);
    cmd.send(Cmd::Shutdown).unwrap();
    task.await.unwrap();
    tokio::time::sleep(MIN).await;
    assert_eq!((g.connected(), g.most.lock().unwrap().1), (2, 1));
    cmd2.send(Cmd::Shutdown).unwrap();
    task2.await.unwrap();
    crate::service::MOCK.with(|m| *m.borrow_mut() = None);
    let _ = (std::fs::remove_file(log), std::fs::remove_file(log2));
}

/// 401 が同時にいくつ来ても確かめるのは 1 度だけで、全員がその結果を使う
#[tokio::test(start_paused = true)]
async fn simultaneous_401s_share_one_confirmation() {
    let h = http(|s, _| match s.line.as_str() {
        "GET /users/@me" => reply(401, "{}").after(Duration::from_secs(3)),
        "GET /slow" => reply(200, "{}").after(Duration::from_secs(1)),
        _ => reply(401, "{}").after(Duration::from_millis(100)),
    })
    .await;
    let r = rig(&h);
    // 確かめている間に、関係のない応答（/slow）が返る
    let (a, b, slow) = tokio::join!(
        r.api.get::<Value>("/a"),
        r.api.get::<Value>("/b"),
        r.api.get::<Value>("/slow")
    );
    assert!(slow.is_ok());
    assert!(is_unauthorized(&a.unwrap_err()) && is_unauthorized(&b.unwrap_err()));
    assert_eq!(h.count(), 4);
}
