package io.github.kokorodonguri.riscord

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ProcessLifecycleOwner
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.sync.withLock
import org.json.JSONArray
import org.json.JSONObject

fun JSONArray.objects(): List<JSONObject> = (0 until length()).mapNotNull { optJSONObject(it) }
fun JSONObject.label(): String = optString("global_name").takeIf { it.isNotBlank() && it != "null" }
    ?: optString("name").takeIf { it.isNotBlank() && it != "null" }
    ?: optString("username", tr("不明","Unknown","未知"))
fun JSONObject.channelLabel(): String = optString("name").takeIf { it.isNotBlank() && it != "null" }
    ?: optJSONArray("recipients")?.objects()?.joinToString(", ") { it.label() }?.takeIf { it.isNotBlank() } ?: "DM"

/** 無料アカウントで送れる添付の上限（Rust 側の UPLOAD_LIMIT と同じ） */
const val UPLOAD_LIMIT=10L*1024*1024
private const val INCOMING_CALL_NOTIFICATION=30
private val CHANNEL_LOAD_ERROR get()=tr("チャンネルを読み込めませんでした。通信状態を確認して再試行してください。","Couldn't load channels. Check your connection and try again.","无法加载频道。请检查网络连接后重试。")
private val HOME_LOAD_ERROR get()=tr("メッセージとサーバーを読み込めませんでした。通信状態を確認して再試行してください。","Couldn't load messages and servers. Check your connection and try again.","无法加载消息和服务器。请检查网络连接后重试。")
private val MESSAGE_LOAD_ERROR get()=tr("メッセージを読み込めませんでした。通信状態を確認して再試行してください。","Couldn't load messages. Check your connection and try again.","无法加载消息。请检查网络连接后重试。")
private val OLDER_LOAD_ERROR get()=tr("以前のメッセージを読み込めませんでした。再試行してください。","Couldn't load older messages. Please try again.","无法加载更早的消息。请重试。")

data class PendingAttachment(val uri:android.net.Uri,val name:String,val size:Long)
data class ChatState(
    val lastChannelId:String?=null,
    val previews:Map<String,JSONObject> = emptyMap(),
    val unreadChannels:Set<String> = emptySet(),
    val attachments:Map<String,PendingAttachment> = emptyMap(),
    val editing:JSONObject?=null,val editDraft:String="",
    val profile: JSONObject? = null, val profileLoading:Boolean=false, val profileSaving:Boolean=false, val profileError:String?=null,
    val me: JSONObject? = null, val guilds: List<JSONObject> = emptyList(),
    val channels: List<JSONObject> = emptyList(), val dms: List<JSONObject> = emptyList(),
    val guild: JSONObject? = null, val channel: JSONObject? = null,
    val messages: List<JSONObject> = emptyList(), val loading: Boolean = false, val channelLoadFailed:Boolean=false, val messageLoadFailed:Boolean=false,
    val homeLoading:Boolean=false, val homeLoadFailed:Boolean=false,
    val pendingPollVotes:Set<String> = emptySet(),
    val sending: Boolean = false, val error: String? = null, val connection: String = "未接続",
    val ticket: String? = null, val qr: JSONObject? = null, val loginBusy: Boolean = false,
    val drafts: Map<String, String> = emptyMap(), val reply: JSONObject? = null,
    val incomingCall:JSONObject? = null,
    val voiceStatus:String = "未接続", val voiceChannel:String? = null, val mute:Boolean=false, val deaf:Boolean=false, val speaker:Boolean=false,
    val persistent: Boolean = false,
    val hasMore: Boolean = true, val hasNewer: Boolean = false, val typing: String? = null,
    /** 保存済みログインで再接続を試みている間 true（ログイン画面ではなく待機画面を出す） */
    val restoring: Boolean = false,
    val status: String = "online",
    /** サーバーID（DM は ""）ごとの user_guild_settings */
    val guildSettings: Map<String,JSONObject> = emptyMap(),
)
class ChatModel(app: Application, restoreSession:Boolean=true,
    private val apiOverride:(suspend (String,String,JSONObject?)->Any?)?=null
) : AndroidViewModel(app) {
    val state = MutableStateFlow(ChatState())
    private val store = TokenStore(app)
    private val settings = app.getSharedPreferences("settings", android.content.Context.MODE_PRIVATE)
    @Volatile private var handle = NativeBridge.create()
    private var historyJob: Job? = null
    private var channelsJob: Job? = null
    private var profileJob: Job? = null
    private val typingTracker=TypingTracker()
    private var typingExpiryJob:Job?=null
    private var typingSendJob:Job?=null
    private var restoreJob: Job? = null
    private var pauseJob: Job? = null
    /** pause と resume を頼んだ順に Rust へ届ける */
    private val gatewayLock = kotlinx.coroutines.sync.Mutex()
    /** チャンネルを開き直したときにすぐ見せる直近のメッセージ。最近使ったものから MESSAGE_CACHE_CHANNELS 件まで */
    private val messageCache=object:LinkedHashMap<String,List<JSONObject>>(16,0.75f,true) {
        override fun removeEldestEntry(eldest:MutableMap.MutableEntry<String,List<JSONObject>>?)=size>MESSAGE_CACHE_CHANNELS
    }
    /** ログイン中のセッションに属する処理。ログアウトでまとめて止め、古いセッションの結果を反映させない */
    private var sessionScope = newSessionScope()
    private fun newSessionScope() = CoroutineScope(viewModelScope.coroutineContext + SupervisorJob(viewModelScope.coroutineContext[Job]))
    /** connect の番号。取り消した・古くなった connect の結果は、番号が違うので捨てる */
    private val tokenGate = SessionTokenGate()
    private var messageArrivalVersion = 0L
    private var pendingChannel: String? = null
    private var foreground = false
    /** 裏にいる間は常駐サービスを起動できない（Android 12+）。前面に戻ったときに再開する */
    private var resumePersistentOnForeground = false
    private var gatewayPaused = false
    private var lastHomeRefresh = 0L
    private var homeRefreshJob:Job? = null
    private var channelRefreshJob:Job? = null
    /** ゲートウェイが切れているか。切れている間に履歴を読んだか */
    private var gatewayDown = false
    private var loadedWhileDown = false
    private var homeRefreshVersion = 0L
    init {
        state.update { it.copy(status=settings.getString("status","online") ?: "online") }
        if(restoreSession) restoreJob = sessionScope.launch { restore() }
        viewModelScope.launch {
            while (isActive) {
                try {
                    // イベントが届くまで Rust 側で待つ（届けばすぐ返る）
                    val session=handle
                    val events = NativeBridge.request(session, JSONObject().put("op", "poll").put("wait_ms", 25_000)) as? JSONArray
                    val list = if(session==handle) events?.objects().orEmpty() else emptyList()
                    list.forEach { receiveEvent(it) }
                    if (list.isNotEmpty()) delay(50)
                } catch (e: Exception) { if (e is CancellationException) throw e; delay(1000) }
            }
        }
        viewModelScope.launch {
            ProcessLifecycleOwner.get().lifecycle.currentStateFlow.collect { lifecycle ->
                foreground = lifecycle.isAtLeast(Lifecycle.State.STARTED)
                if (foreground) cancelIncomingCallNotification()
                if (foreground && resumePersistentOnForeground) {
                    resumePersistentOnForeground=false
                    if (state.value.me!=null && settings.getBoolean("persistent", false) && !state.value.persistent) setPersistent(true, remember = false)
                }
                updateGateway()
            }
        }
    }
    private fun task(block: suspend () -> Unit) {launchTask(block)}
    private fun launchTask(block: suspend () -> Unit):Job {
        val session=handle
        return sessionScope.launch {
        try { block() } catch (e: Exception) {
            if (e is CancellationException) throw e
            if (session!=handle) return@launch
            if (e is AuthExpiredException) { expire(e.message); return@launch }
            state.update { it.copy(error = userFacingError(e), loginBusy = false) }
        }
    } }
    private fun sendingTask(block: suspend () -> Unit) {
        val session=handle
        task {
            try { block() } catch (e: Exception) {
                if(e !is CancellationException && session==handle) state.update {it.copy(sending=false)}
                throw e
            }
        }
    }
    suspend fun rest(path: String, method: String = "GET", body: JSONObject? = null): Any? {
        apiOverride?.let {return it(path,method,body)}
        val input = JSONObject().put("op", "rest").put("path", path).put("method", method)
        if (body != null) input.put("body", body)
        return NativeBridge.request(handle, input)
    }
    fun dismissError() { state.update { it.copy(error = null) } }
    fun notificationPermissionDenied() {
        state.update { it.copy(error = tr("通知が許可されていません。設定アプリの「通知」で Riscord を許可してください。","Notifications aren't allowed. Allow them for Riscord in Settings → Notifications.","未允许通知。请在系统设置的“通知”中允许 Riscord。")) }
    }

    /** 保存済みトークンで接続する。通信エラーなら再試行し、認証切れのときだけ保存を消す */
    private suspend fun restore() {
        val restoreGeneration = tokenGate.current()
        val token = try { withContext(Dispatchers.IO) { tokenGate.store { store.load() } } } catch (e: Exception) {
            if (e is CancellationException) throw e
            currentCoroutineContext().ensureActive()
            if (e is SavedLoginUnreadableException) tokenGate.ifCurrent(restoreGeneration) {
                state.update { it.copy(error = tr("保存済みログインを読み込めなくなりました。ログインし直してください。","Your saved login can no longer be read. Please log in again.","已无法读取保存的登录信息。请重新登录。")) }
            } else tokenGate.ifCurrent(restoreGeneration) {
                state.update { it.copy(error = tr("保存済みログインを読み込めませんでした。アプリを再起動するか、ログインし直してください。","Couldn't load your saved login. Restart the app or log in again.","无法读取已保存的登录信息。请重启应用或重新登录。")) }
            }
            return
        } ?: return
        state.update { it.copy(restoring = true, connection = "接続中") }
        var wait = 2_000L
        while (currentCoroutineContext().isActive) {
            try {
                connect(token, false)
                if (state.value.me != null) { state.update { it.copy(restoring = false, error = null) }; return }
            } catch (e: AuthExpiredException) {
                currentCoroutineContext().ensureActive()
                tokenGate.store { if (runCatching { store.load() }.getOrNull() == token) store.clear() }
                state.update { it.copy(restoring = false, error = e.message) }
                return
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                state.update { it.copy(connection = tr("接続できません。${wait / 1000}秒後に再試行します","Can't connect. Retrying in ${wait / 1000} seconds","无法连接。${wait / 1000} 秒后重试"), error = tr("接続できませんでした。通信状態を確認してください。","Couldn't connect. Check your connection.","无法连接。请检查网络连接。")) }
            }
            delay(wait)
            wait = (wait * 2).coerceAtMost(60_000)
        }
    }
    /** 再接続の待機をやめてログイン画面へ（保存したログインは消す） */
    fun cancelRestore() {
        restoreJob?.cancel(); restoreJob = null
        // 待っている connect の結果を捨てる（あとから終わっても、つながったことにしない）
        tokenGate.invalidateAndClear { store.clear() }
        state.update { it.copy(restoring = false, error = null, connection = "未接続", loading = false, loginBusy = false) }
    }
    private fun stopRestore() { restoreJob?.cancel(); restoreJob = null; state.update { it.copy(restoring = false) } }
    fun login(email: String, password: String, code: String) = task {
        stopRestore()
        state.update { it.copy(loginBusy = true, error = null) }
        val ticket = state.value.ticket
        NativeBridge.request(handle, JSONObject().put("op", "login").put("mode", if (ticket == null) "password" else "mfa")
            .put("email", email).put("password", password).put("ticket", ticket).put("code", code))
    }
    fun qrLogin() = task {
        stopRestore()
        state.update { it.copy(loginBusy = true, qr = null, ticket = null, error = null) }
        NativeBridge.request(handle, JSONObject().put("op", "login").put("mode", "qr"))
    }
    fun tokenLogin(token: String) = task { stopRestore(); connect(token.trim(), true) }
    /** 新しい connect は、待っている古い connect より優先する（古い方の結果は捨てる） */
    private suspend fun connect(token: String, save: Boolean) {
        val attempt = tokenGate.next()
        val session = handle
        fun current() = session == handle && attempt == tokenGate.current()
        var accepted = false
        state.update { it.copy(loading = true, loginBusy = true, error = null) }
        try {
            val me = NativeBridge.request(session, JSONObject().put("op", "connect").put("token", token).put("status", state.value.status).put("attempt", attempt)) as JSONObject
            // 待っている間にログアウト・取り消し・新しいログインがあったら、古いトークンを保存したり画面を戻したりしない
            if (!current()) return
            if (save) withContext(Dispatchers.IO) {
                tokenGate.ifCurrent(attempt) { store.save(token) }
            }
            if (!current()) return
            accepted = true
            gatewayPaused = false
            state.update { it.copy(me = me, loginBusy = false, ticket = null, qr = null) }
            refreshHome()
            pendingChannel?.let { openFromNotification(it) }
            // 前回オンにしていた常駐をつなぎ直す
            if (settings.getBoolean("persistent", false) && !state.value.persistent) {
                if (foreground) setPersistent(true, remember = false) else resumePersistentOnForeground = true
            }
            updateGateway()
        } finally {
            // JNI の connect はコルーチンを取り消しても止まらず、Rust 側ではつながっていることがある。
            // 採用しなかった connect は止める（新しい connect が始まっていれば Rust 側で何もしない）
            if (!accepted && session == handle) viewModelScope.launch {
                runCatching { NativeBridge.request(session, JSONObject().put("op", "disconnect").put("attempt", attempt)) }
            }
            if (current()) state.update { it.copy(loading = false, loginBusy = false) }
        }
    }
    /** トークンが無効になったとき。保存を消してログイン画面へ戻す */
    private fun expire(message: String?) {
        logout()
        state.update { it.copy(error = message ?: tr("ログインの有効期限が切れました。もう一度ログインしてください。","Your login has expired. Please log in again.","登录已过期。请重新登录。")) }
    }
    private suspend fun refreshHome() {
        val session=handle
        val owner=state.value.me?.optString("id")
        val version=++homeRefreshVersion
        fun current()=session==handle && owner!=null && owner==state.value.me?.optString("id") && version==homeRefreshVersion
        if(current()) state.update {it.copy(homeLoading=true,homeLoadFailed=false,error=if(it.error==HOME_LOAD_ERROR) null else it.error)}
        try {
            val (gs,ds)=coroutineScope {
                val guilds = async { (rest("/users/@me/guilds") as JSONArray).objects() }
                val dms = async { (rest("/users/@me/channels") as JSONArray).objects() }
                guilds.await() to dms.await()
            }
            currentCoroutineContext().ensureActive()
            if(current()) {
                lastHomeRefresh = System.currentTimeMillis()
                state.update { it.copy(guilds = gs, dms = ds,homeLoading=false,homeLoadFailed=false) }
            }
        } catch(e:CancellationException) {
            if(current()) state.update {it.copy(homeLoading=false,homeLoadFailed=true)}
            throw e
        }
        catch(e:AuthExpiredException) {
            if(current()) {state.update {it.copy(homeLoading=false,homeLoadFailed=true)};throw e}
        }
        catch(e:Exception) {
            if(current()) state.update {it.copy(homeLoading=false,homeLoadFailed=true,error=if(it.channel==null && it.guild==null && it.dms.isEmpty()) it.error else HOME_LOAD_ERROR)}
        }
    }
    fun retryHome() {
        val s=state.value
        if(s.me!=null && !s.homeLoading && s.homeLoadFailed) task {refreshHome()}
    }

    /** 画面を閉じていて常駐も通話もしていないときは、少し待ってから Gateway を切る */
    private fun updateGateway() {
        val s = state.value
        if (s.me == null || apiOverride != null) return
        val active = foreground || s.persistent || s.voiceChannel != null || s.voiceStatus != "未接続"
        if (active) {
            pauseJob?.cancel(); pauseJob = null
            if (gatewayPaused) {
                gatewayPaused = false
                task { gatewayLock.withLock { NativeBridge.request(handle, JSONObject().put("op", "resume")) } }
            }
        } else if (!gatewayPaused && pauseJob == null) {
            pauseJob = sessionScope.launch {
                delay(60_000)
                // 頼む前に一時停止扱いにする。頼んでいる間に前面に戻ったら、resume が（pause のあとに）送られる
                gatewayPaused = true
                pauseJob = null
                gatewayLock.withLock { runCatching { NativeBridge.request(handle, JSONObject().put("op", "pause")) } }
                if (gatewayPaused) state.update { it.copy(connection = "一時停止中") }
            }
        }
    }

    internal fun receiveEvent(v: JSONObject) {
        val d = v.optJSONObject("d") ?: JSONObject()
        when (v.optString("t")) {
            "CALL_CREATE", "CALL_UPDATE" -> {
                val ringing=d.optJSONArray("ringing")
                val me=state.value.me?.optString("id")
                if(ringing!=null && (0 until ringing.length()).any {ringing.optString(it)==me}) {
                    val channel=state.value.dms.firstOrNull {it.optString("id")==d.optString("channel_id")}
                        ?: JSONObject().put("id",d.optString("channel_id")).put("type",1).put("name",tr("DM通話","DM call","私信通话"))
                    state.update {it.copy(incomingCall=channel)}
                    if(!foreground) notifyIncomingCall(channel)
                } else clearIncomingCall(d.optString("channel_id"))
            }
            "CALL_DELETE" -> clearIncomingCall(d.optString("channel_id"))
            "VOICE" -> {
                val status=d.optString("status")
                state.update { it.copy(voiceStatus=status,voiceChannel=d.optString("channel_id").takeIf {id->id.isNotEmpty()},
                    speaker=if(status=="未接続") false else it.speaker,
                    error=if(d.optString("error").isNotEmpty()) tr("通話に接続できませんでした。通信状態を確認して再試行してください。","Couldn't join the call. Check your connection and try again.","无法加入通话。请检查网络连接后重试。") else it.error) }
                if(status=="未接続") getApplication<Application>().stopService(android.content.Intent(getApplication(),CallService::class.java))
                updateGateway()
            }
            "LOGIN_TOKEN" -> task { connect(d.getString("token"), true) }
            "LOGIN_MFA" -> state.update { it.copy(ticket = d.getString("ticket"), loginBusy = false) }
            "LOGIN_QR" -> state.update { it.copy(qr = d.optJSONObject("modules"), loginBusy = false) }
            "LOGIN_SCANNED" -> state.update { it.copy(connection = d.optString("name").let {tr("$it の承認待ち","Waiting for $it to approve","等待 $it 批准")}) }
            "ERROR" -> state.update { it.copy(error = d.optString("message"), loginBusy = false) }
            "AUTH_EXPIRED" -> if (state.value.me != null) expire(null)
            "CONNECTION" -> {gatewayDown=true;state.update { it.copy(connection = d.optString("status")) }}
            "READY" -> {
                gatewayDown=false;loadedWhileDown=false
                subscribeTyping()
                val entries=d.optJSONArray("guild_settings")?.objects().orEmpty()
                state.update { it.copy(guildSettings=entries.associateBy { e -> e.nonNull("guild_id") ?: "" }) }
                // 接続直後は connect() で取得したばかりなので取り直さない
                if (System.currentTimeMillis() - lastHomeRefresh > 10_000) resync()
            }
            // 再開できたときは、切れていた間のイベントを Discord が送り直すので取り直さない
            // ただし、切れている間に失敗した読み込みはやり直す。切れている間に読んだ履歴は、
            // 送り直されたイベントでリアクションなどを二重に数えるので読み直す
            "RESUMED" -> {
                val reload=loadedWhileDown
                gatewayDown=false;loadedWhileDown=false
                subscribeTyping()
                retryHome();retryChannels();retryMessages()
                if(reload && !state.value.loading) state.value.channel?.let {loadLatestMessages(it.getString("id"))}
            }
            "RESYNC" -> {subscribeTyping();resync()}
            "USER_GUILD_SETTINGS_UPDATE" -> state.update { it.copy(guildSettings=it.guildSettings+((d.nonNull("guild_id") ?: "") to d)) }
            "CHANNEL_CREATE", "CHANNEL_UPDATE", "CHANNEL_DELETE" -> {
                val guildId=d.nonNull("guild_id")
                // まとめて変わることがあるので、少し待って 1 回だけ取り直す
                if (guildId == null) {
                    if(homeRefreshJob?.isActive!=true) homeRefreshJob=launchTask {delay(LIST_REFRESH_DELAY);refreshHome()}
                } else if(state.value.guild?.optString("id")==guildId && channelRefreshJob?.isActive!=true) {
                    channelRefreshJob=launchTask {
                        delay(LIST_REFRESH_DELAY)
                        state.value.guild?.takeIf {it.optString("id")==guildId}?.let(::refreshChannels)
                    }
                }
            }
            "MESSAGE_CREATE" -> {
                val channelId=d.optString("channel_id")
                state.update { old -> old.copy(
                    previews=old.previews+(channelId to d),
                    dms=old.dms.map {if(it.optString("id")==channelId) JSONObject(it.toString()).put("last_message_id",d.optString("id")) else it},
                    unreadChannels=if(old.channel?.optString("id")!=channelId && d.optJSONObject("author")?.optString("id")!=old.me?.optString("id")) old.unreadChannels+channelId else old.unreadChannels
                ) }
                if(channelId==state.value.channel?.optString("id")) {
                    typingTracker.remove(d.optJSONObject("author")?.optString("id").orEmpty())
                    refreshTyping()
                }
                notifyMessage(d)
                confirmSent(d)
                if (channelId == state.value.channel?.optString("id")) {
                    messageArrivalVersion++
                    state.update { old -> if(old.hasNewer && old.messages.none { it.optString("id")==d.optString("id") }) old else old.copy(messages = upsertMessage(old.messages, d)) }
                }
            }
            "MESSAGE_UPDATE" -> state.update { old -> old.copy(messages = old.messages.map { msg ->
                if (msg.optString("id") != d.optString("id")) msg else JSONObject(msg.toString()).apply { d.keys().forEach { key -> put(key, d.get(key)) } }
            }) }
            "MESSAGE_DELETE_BULK" -> {
                val ids=d.optJSONArray("ids")?.let { a -> (0 until a.length()).map { a.optString(it) }.toSet() }.orEmpty()
                val channelId=d.optString("channel_id")
                if(ids.isNotEmpty()) state.update { old -> old.copy(messages = old.messages.filterNot { it.optString("id") in ids && it.optString("channel_id") == channelId }) }
            }
            "GUILD_CREATE" -> {
                val id=d.nonNull("id")
                if(id!=null && !d.optBoolean("unavailable")) state.update { old ->
                    val known=old.guilds.firstOrNull { it.optString("id")==id }
                    val merged=JSONObject(known?.toString() ?: "{}").put("id",id)
                    d.nonNull("name")?.let { merged.put("name",it) }
                    merged.put("icon",d.nonNull("icon") ?: JSONObject.NULL)
                    old.copy(guilds=if(known==null) old.guilds+merged else old.guilds.map { if(it.optString("id")==id) merged else it })
                }
            }
            "GUILD_DELETE" -> {
                // unavailable は障害で一時的に使えないだけ。抜けた・追い出されたときだけ一覧から消す
                val id=d.nonNull("id")
                if(id!=null && !d.optBoolean("unavailable")) {
                    val open=state.value.guild?.optString("id")==id
                    state.update { old -> old.copy(guilds=old.guilds.filterNot { it.optString("id")==id }, guildSettings=old.guildSettings-id) }
                    if(open) selectGuild(null)
                }
            }
            "MESSAGE_DELETE" -> state.update { old -> old.copy(messages = old.messages.filterNot { it.optString("id") == d.optString("id") && it.optString("channel_id") == d.optString("channel_id") }) }
            "MESSAGE_POLL_VOTE_ADD", "MESSAGE_POLL_VOTE_REMOVE" -> {
                val added=v.optString("t")=="MESSAGE_POLL_VOTE_ADD"
                val mine=d.optString("user_id")==state.value.me?.optString("id")
                state.update { old -> old.copy(messages=old.messages.map { msg ->
                    if(msg.optString("id")!=d.optString("message_id") || msg.optString("channel_id")!=d.optString("channel_id")) msg
                    else applyPollVote(msg,d.optInt("answer_id"),added,mine)
                }) }
            }
            "MESSAGE_REACTION_ADD", "MESSAGE_REACTION_REMOVE" -> {
                val added=v.optString("t")=="MESSAGE_REACTION_ADD"
                val mine=d.optString("user_id")==state.value.me?.optString("id")
                state.update { old -> old.copy(messages = old.messages.map { msg ->
                    if (msg.optString("id") != d.optString("message_id")) msg else applyReaction(msg, d.optJSONObject("emoji") ?: JSONObject(), added, mine)
                }) }
            }
            "TYPING_START" -> {
                val current=state.value
                val user=d.optString("user_id")
                if(d.optString("channel_id")==current.channel?.optString("id")&&user.isNotBlank()&&user!=current.me?.optString("id")) {
                    val member=d.optJSONObject("member")
                    val info=member?.optJSONObject("user") ?: d.optJSONObject("user")
                        ?: current.channel?.optJSONArray("recipients")?.objects()?.firstOrNull {it.optString("id")==user}
                        ?: current.messages.firstOrNull {it.optJSONObject("author")?.optString("id")==user}?.optJSONObject("author")
                    val name=member?.nonNull("nick") ?: info?.label() ?: tr("誰か","Someone","某人")
                    typingTracker.start(user,name)
                    refreshTyping()
                }
            }
        }
    }
    private fun refreshTyping() {
        typingExpiryJob?.cancel()
        val channel=state.value.channel?.optString("id")
        state.update {it.copy(typing=if(channel==null) null else typingTracker.label())}
        if(channel==null) return
        typingExpiryJob=sessionScope.launch {
            while(state.value.channel?.optString("id")==channel) {
                val wait=typingTracker.nextExpiry() ?: break
                delay(wait)
                state.update {it.copy(typing=typingTracker.label())}
            }
        }
    }
    private fun clearTyping() {
        typingExpiryJob?.cancel();typingSendJob?.cancel();typingTracker.clear()
        state.update {it.copy(typing=null)}
    }
    private fun subscribeTyping() {
        if(apiOverride!=null) return
        val s=state.value
        val guild=s.guild?.optString("id") ?: return
        val channel=s.channel?.optString("id") ?: return
        sessionScope.launch {
            try {NativeBridge.request(handle,JSONObject().put("op","subscribe_typing").put("guild",guild).put("channel",channel))}
            catch(e:Exception) {if(e is CancellationException) throw e}
        }
    }
    private fun notifyTyping(channel:String) {
        if(state.value.me==null||typingSendJob?.isActive==true||!typingTracker.reserveSend(channel)) return
        typingSendJob=sessionScope.launch {
            try {rest("/channels/$channel/typing","POST")}
            catch(e:Exception) {if(e is CancellationException) throw e} // Best effort; keep composing on failure.
        }
    }
    private fun resync() = task {
        if (state.value.me != null) {
            val session=handle
            val owner=state.value.me?.optString("id")
            refreshHome()
            if(session==handle && owner==state.value.me?.optString("id") && !state.value.loading) state.value.channel?.let { loadLatestMessages(it.getString("id")) }
        }
    }
    fun selectGuild(guild: JSONObject?) {
        clearTyping()
        cacheMessages()
        historyJob?.cancel()
        channelsJob?.cancel()
        state.update { it.copy(guild = guild, channel = null, channels = emptyList(), messages = emptyList(), reply = null, loading = guild != null,channelLoadFailed=false,messageLoadFailed=false,error=if(it.error==CHANNEL_LOAD_ERROR || it.error==MESSAGE_LOAD_ERROR || it.error==OLDER_LOAD_ERROR) null else it.error) }
        if (guild != null) refreshChannels(guild)
    }
    private fun refreshChannels(guild:JSONObject) {
        channelsJob?.cancel()
        state.update {it.copy(channelLoadFailed=false,loading=if(it.channel==null) true else it.loading,error=if(it.error==CHANNEL_LOAD_ERROR) null else it.error)}
        channelsJob=sessionScope.launch {
            try { loadChannels(guild) }
            catch (e: CancellationException) { throw e }
            catch (e: AuthExpiredException) { expire(e.message) }
            catch (e: Exception) {
                if(state.value.guild?.optString("id")==guild.optString("id"))
                    state.update { it.copy(loading=if(it.channel==null) false else it.loading,channelLoadFailed=true,error=if(it.channel==null && it.channels.isEmpty()) it.error else CHANNEL_LOAD_ERROR) }
            }
        }
    }
    fun retryChannels() {
        val s=state.value
        if(s.channel==null && !s.loading && s.channelLoadFailed) s.guild?.let(::refreshChannels)
    }
    private suspend fun loadChannels(guild: JSONObject) {
        val channels = (rest("/guilds/${guild.getString("id")}/channels") as JSONArray).objects().sortedBy { it.optInt("position") }
        currentCoroutineContext().ensureActive()
        if (state.value.guild?.optString("id") == guild.optString("id")) state.update { it.copy(channels = channels, loading = if(it.channel==null) false else it.loading) }
    }
    private fun cacheMessages() {state.value.channel?.optString("id")?.let {messageCache[it]=state.value.messages.takeLast(MESSAGE_CACHE_PER_CHANNEL)}}
    fun openChannel(channel: JSONObject) {
        clearTyping()
        cacheMessages()
        historyJob?.cancel()
        val id=channel.getString("id")
        state.update { it.copy(channel = channel, lastChannelId=id, messages = messageCache[id].orEmpty(), loading = true, hasMore = true, hasNewer = false, messageLoadFailed=false, reply = null, editing=null,editDraft="",typing = null, unreadChannels=it.unreadChannels-id) }
        subscribeTyping()
        loadLatestMessages(id)
    }
    private fun loadLatestMessages(id:String) {
        historyJob?.cancel()
        state.update {it.copy(loading=true,messageLoadFailed=false,error=if(it.error==MESSAGE_LOAD_ERROR || it.error==OLDER_LOAD_ERROR) null else it.error)}
        historyJob = sessionScope.launch { try { refreshMessages(id) } catch(e: Exception) {
            if(e is CancellationException) throw e
            if(e is AuthExpiredException) { expire(e.message); return@launch }
            if(state.value.channel?.optString("id")==id) state.update { it.copy(error = if(it.messages.isEmpty()) it.error else MESSAGE_LOAD_ERROR, loading = false,messageLoadFailed=true) }
        } }
    }
    fun retryMessages() {
        val s=state.value
        if(!s.loading && s.messageLoadFailed) s.channel?.optString("id")?.let(::loadLatestMessages)
    }
    private suspend fun refreshMessages(id: String, before: String? = null, after: String? = null) {
        val arrivalAtStart = messageArrivalVersion
        val list = (rest("/channels/$id/messages?limit=50" + (before?.let { "&before=$it" } ?: after?.let { "&after=$it" } ?: "")) as JSONArray).objects()
        currentCoroutineContext().ensureActive()
        if(gatewayDown) loadedWhileDown=true
        if (state.value.channel?.optString("id") == id) state.update { old ->
            val page = mergeHistoryWindow(old.messages, list, before != null, after != null,
                old.hasMore, old.hasNewer, arrivalAtStart != messageArrivalVersion, MESSAGE_LIMIT, 50) { it.optString("id") }
            old.copy(messages = page.items, loading = false,
                hasMore = page.hasOlder, hasNewer = page.hasNewer,
                messageLoadFailed=if(before==null && after==null) false else old.messageLoadFailed)
        }
    }
    fun older() {
        val s=state.value; val id=s.channel?.optString("id") ?: return
        if (s.loading || s.messageLoadFailed || !s.hasMore) return
        state.update { it.copy(loading = true,error=if(it.error==OLDER_LOAD_ERROR) null else it.error) }
        historyJob=sessionScope.launch {
            try { refreshMessages(id,s.messages.firstOrNull()?.optString("id")) }
            catch (e: CancellationException) { throw e }
            catch (e: AuthExpiredException) { expire(e.message) }
            catch (e: Exception) {
                if(state.value.channel?.optString("id")==id)
                    state.update { it.copy(loading=false,error=OLDER_LOAD_ERROR) }
            }
        }
    }
    fun newer() {
        val s=state.value; val id=s.channel?.optString("id") ?: return
        if(s.loading || !s.hasNewer || s.messages.isEmpty()) return
        state.update { it.copy(loading=true) }
        historyJob=sessionScope.launch {
            try { refreshMessages(id, after=s.messages.last().optString("id")) }
            catch(e:CancellationException) { throw e }
            catch(e:AuthExpiredException) { expire(e.message) }
            catch(e:Exception) { if(state.value.channel?.optString("id")==id) state.update { it.copy(loading=false,error=MESSAGE_LOAD_ERROR) } }
        }
    }
    fun latest() { state.value.channel?.optString("id")?.let(::loadLatestMessages) }
    fun back() {
        clearTyping(); cacheMessages(); historyJob?.cancel()
        val guild=state.value.guild
        state.update { it.copy(channel = null, reply = null, editing=null,editDraft="",messageLoadFailed=false,error=if(it.error==MESSAGE_LOAD_ERROR || it.error==OLDER_LOAD_ERROR) null else it.error,loading = guild!=null && it.channels.isEmpty()) }
        if(guild!=null && state.value.channels.isEmpty() && channelsJob?.isActive!=true) {
            refreshChannels(guild)
        }
    }
    fun draft(value: String) {
        val s=state.value;val id=s.channel?.optString("id") ?: return
        if(s.editing!=null) return
        state.update {it.copy(drafts=it.drafts+(id to value))}
        if(value.isNotBlank()&&value!=s.drafts[id]) notifyTyping(id)
    }
    fun reply(message: JSONObject?) { state.update { it.copy(reply = message) } }
    fun send() {
        val s=state.value
        if(s.sending) return
        if(s.editing!=null) {submitEdit();return}
        s.channel?.optString("id")?.let {id->s.attachments[id]?.let {upload(it.uri);return}}
        sendText()
    }
    /** 結果をまだ確かめていない送信（中身と nonce）。同じものを送り直すときは nonce も同じにして、二重に投稿されないようにする */
    private var unconfirmedSend: Pair<List<String?>,Long>? = null
    private fun nonceFor(key:List<String?>):Long {
        val now=System.currentTimeMillis()
        val nonce=unconfirmedSend?.takeIf {it.first==key && now-it.second<120_000}?.second ?: now
        unconfirmedSend=key to nonce
        return nonce
    }
    /** 失敗したと伝えた送信が実は届いていたら、入力欄に残した分を消す（もう一度送ると二重になるため） */
    private fun confirmSent(message:JSONObject) {
        val (key,nonce)=unconfirmedSend ?: return
        if(state.value.sending || message.optString("nonce")!=nonce.toString()) return
        unconfirmedSend=null
        val channel=key[0] ?: return
        state.update {old->old.copy(
            drafts=if(old.drafts[channel]==key[1]) old.drafts+(channel to "") else old.drafts,
            attachments=if(key[3]!=null && old.attachments[channel]?.uri?.toString()==key[3]) old.attachments-channel else old.attachments)}
    }
    private fun sendText() = sendingTask {
        val s=state.value; val id=s.channel?.optString("id") ?: return@sendingTask
        val session=handle;val owner=s.me?.optString("id")
        val text=s.drafts[id].orEmpty(); if(text.isBlank() || s.sending) return@sendingTask
        state.update { it.copy(sending = true) }
        val nonce=nonceFor(listOf(id,text,s.reply?.optString("id"),null))
        val body=JSONObject().put("content",text).put("nonce",nonce.toString()).put("enforce_nonce",true)
        s.reply?.let { body.put("message_reference", JSONObject().put("message_id",it.getString("id")).put("channel_id",id)) }
        val message=rest("/channels/$id/messages","POST",body) as JSONObject
        unconfirmedSend=null
        if(session!=handle || state.value.me?.optString("id")!=owner) return@sendingTask
        state.update { old -> old.copy(sending=false, drafts=if(old.drafts[id]==text) old.drafts+(id to "") else old.drafts,
            reply=if(old.channel?.optString("id")==id && old.reply?.optString("id")==s.reply?.optString("id")) null else old.reply,
            messages=if(old.channel?.optString("id")==id && !old.hasNewer) upsertMessage(old.messages,message) else old.messages) }
    }
    fun stageAttachment(uri:android.net.Uri, channelId:String?=state.value.channel?.optString("id"), ownerId:String?=state.value.me?.optString("id")) = task {
        val id=channelId ?: return@task
        val owner=ownerId ?: return@task
        if(state.value.me?.optString("id")!=owner) return@task
        val attachment=withContext(Dispatchers.IO) {
            var name=tr("添付ファイル","Attachment","附件"); var size=-1L
            getApplication<Application>().contentResolver.query(uri,arrayOf(android.provider.OpenableColumns.DISPLAY_NAME,android.provider.OpenableColumns.SIZE),null,null,null)?.use {cursor->
                if(cursor.moveToFirst()) {name=cursor.getString(0) ?: name; if(!cursor.isNull(1)) size=cursor.getLong(1)}
            }
            require(size<=UPLOAD_LIMIT) {"添付は10MBまでです"}
            PendingAttachment(uri,name,size)
        }
        state.update {if(it.me?.optString("id")==owner) it.copy(attachments=it.attachments+(id to attachment)) else it}
    }
    fun removeAttachment() {val id=state.value.channel?.optString("id") ?: return;state.update {it.copy(attachments=it.attachments-id)}}
    fun beginEdit(message:JSONObject) {state.update {it.copy(editing=message,editDraft=message.optString("content"),reply=null)}}
    fun cancelEdit() {state.update {it.copy(editing=null,editDraft="")}}
    fun editDraft(text:String) {state.update {if(it.editing!=null) it.copy(editDraft=text) else it}}
    private fun submitEdit() = sendingTask {
        val s=state.value;val message=s.editing ?: return@sendingTask
        val session=handle;val owner=s.me?.optString("id")
        if(s.editDraft.isBlank()||s.sending) return@sendingTask
        state.update {it.copy(sending=true)}
        val updated=rest("/channels/${message.getString("channel_id")}/messages/${message.getString("id")}","PATCH",JSONObject().put("content",s.editDraft)) as JSONObject
        if(session!=handle || state.value.me?.optString("id")!=owner) return@sendingTask
        state.update {old->
            val sameEdit=old.channel?.optString("id")==message.optString("channel_id") && old.editing?.optString("id")==message.optString("id") && old.editDraft==s.editDraft
            old.copy(sending=false,editing=if(sameEdit) null else old.editing,editDraft=if(sameEdit) "" else old.editDraft,messages=if(old.channel?.optString("id")==message.optString("channel_id")) old.messages.map {if(it.optString("id")==updated.optString("id")) updated else it} else old.messages)
        }
    }
    /** ファイルの中身は Kotlin 側で読まず、開いた fd を Rust へ渡す。 */
    fun upload(uri: android.net.Uri) = sendingTask {
        val snapshot=state.value; val channel=snapshot.channel?.optString("id") ?: return@sendingTask
        val session=handle;val owner=snapshot.me?.optString("id")
        if(snapshot.sending) return@sendingTask
        state.update { it.copy(sending=true) }
        val content=snapshot.drafts[channel].orEmpty()
        val nonce=nonceFor(listOf(channel,content,snapshot.reply?.optString("id"),uri.toString()))
        val resolver=getApplication<Application>().contentResolver
        val message=withContext(Dispatchers.IO) {
            val filename=snapshot.attachments[channel]?.name ?: resolver.query(uri,arrayOf(android.provider.OpenableColumns.DISPLAY_NAME),null,null,null)?.use { cursor ->
                if(cursor.moveToFirst()) cursor.getString(0) else null
            } ?: "attachment"
            val descriptor=resolver.openFileDescriptor(uri,"r") ?: error("ファイルを開けませんでした")
            descriptor.use {
                val request=JSONObject().put("op","upload").put("channel",channel).put("filename",filename).put("fd",it.fd).put("content",content)
                    .put("nonce",nonce.toString())
                snapshot.reply?.optString("id")?.takeIf {id->id.isNotEmpty()}?.let {id->request.put("reply_to",id)}
                NativeBridge.request(session,request) as JSONObject
            }
        }
        unconfirmedSend=null
        if(session!=handle || state.value.me?.optString("id")!=owner) return@sendingTask
        state.update { old -> old.copy(sending=false,attachments=if(old.attachments[channel]?.uri==uri) old.attachments-channel else old.attachments,drafts=if(old.drafts[channel]==content) old.drafts+(channel to "") else old.drafts,
            reply=if(old.channel?.optString("id")==channel && old.reply?.optString("id")==snapshot.reply?.optString("id")) null else old.reply,
            messages=if(old.channel?.optString("id")==channel && !old.hasNewer) upsertMessage(old.messages,message) else old.messages) }
    }
    fun edit(message: JSONObject, text: String) = task {
        val id=message.getString("channel_id")
        val updated=rest("/channels/$id/messages/${message.getString("id")}","PATCH",JSONObject().put("content",text)) as JSONObject
        state.update { s -> s.copy(messages=s.messages.map { if(it.optString("id")==updated.optString("id")) updated else it }) }
    }
    fun delete(message: JSONObject) = task {
        rest("/channels/${message.getString("channel_id")}/messages/${message.getString("id")}","DELETE")
        state.update { s -> s.copy(messages=s.messages.filterNot { it.optString("id")==message.optString("id") }) }
    }
    fun joinVoice(channel:JSONObject,guild:String?,ring:Boolean=true) = task {
        val app=getApplication<Application>()
        require(app.checkSelfPermission(android.Manifest.permission.RECORD_AUDIO)==android.content.pm.PackageManager.PERMISSION_GRANTED) { "マイクの許可が必要です" }
        val shouldRing=ring && state.value.incomingCall?.optString("id")!=channel.optString("id")
        state.update {it.copy(incomingCall=null)}
        cancelIncomingCallNotification()
        app.startForegroundService(android.content.Intent(app,CallService::class.java))
        try {
            NativeBridge.request(handle,JSONObject().put("op","voice_join").put("channel",channel.getString("id")).put("guild",guild).put("ring",guild==null&&shouldRing))
        } catch(e:Exception) {
            // stopService だと startForeground 前に止まって落ちることがある。サービス自身に前面化のあとで止めさせる
            runCatching {app.startService(android.content.Intent(app,CallService::class.java).setAction(CallService.ACTION_ABORT))}
                .onFailure {app.stopService(android.content.Intent(app,CallService::class.java))}
            throw e
        }
    }
    fun dismissCall() = task {
        val channel=state.value.incomingCall
        state.update {it.copy(incomingCall=null)}
        cancelIncomingCallNotification()
        // デスクトップ（src/net/rest.rs の StopRinging）と同じ本文
        channel?.let {rest("/channels/${it.getString("id")}/call/stop-ringing","POST",JSONObject().put("recipients",JSONObject.NULL))}
    }
    fun leaveVoice() = task {
        try { NativeBridge.request(handle,JSONObject().put("op","voice_leave")) }
        finally {
            getApplication<Application>().stopService(android.content.Intent(getApplication(),CallService::class.java))
            state.update {it.copy(voiceStatus="未接続",voiceChannel=null,speaker=false)}
            updateGateway()
        }
    }
    @Suppress("DEPRECATION")
    fun speaker(enabled:Boolean) {
        val audio=getApplication<Application>().getSystemService(android.media.AudioManager::class.java)
        if(android.os.Build.VERSION.SDK_INT>=31) {
            if(enabled) {
                audio.availableCommunicationDevices.firstOrNull {it.type==android.media.AudioDeviceInfo.TYPE_BUILTIN_SPEAKER}?.let {audio.setCommunicationDevice(it)}
            } else audio.clearCommunicationDevice()
        } else { audio.isSpeakerphoneOn=enabled }
        state.update {it.copy(speaker=enabled)}
    }
    fun voiceFlags(mute:Boolean,deaf:Boolean) = task {
        NativeBridge.request(handle,JSONObject().put("op","voice_flags").put("mute",mute).put("deaf",deaf))
        state.update {it.copy(mute=mute,deaf=deaf)}
    }
    fun loadMyProfile() {
        val id=state.value.me?.optString("id") ?: return
        profileJob?.cancel()
        state.update { it.copy(profile=null,profileLoading=true,profileError=null) }
        profileJob=sessionScope.launch {
            try {
                val profile=rest("/users/$id/profile") as JSONObject
                currentCoroutineContext().ensureActive()
                val userProfile=profile.optJSONObject("user_profile") ?: error("missing user profile")
                check(userProfile.isNull("bio") || userProfile.opt("bio") is String)
                if(state.value.me?.optString("id")==id) state.update { it.copy(profile=userProfile,profileLoading=false) }
            } catch(e: CancellationException) { throw e }
            catch(e: AuthExpiredException) { expire(e.message) }
            catch(e: Exception) {
                if(state.value.me?.optString("id")==id) state.update { it.copy(profileLoading=false,profileError=tr("プロフィールを読み込めませんでした。通信状態を確認して再試行してください。","Couldn't load your profile. Check your connection and try again.","无法加载你的个人资料。请检查网络连接后重试。")) }
            }
        }
    }
    /** 変更が確定した項目から状態を更新し、失敗時は編集画面を維持する。 */
    fun saveProfile(name: String, bio: String, status: String, onSaved:()->Unit = {}) {
        val s=state.value
        if(s.profileSaving || s.profile==null || name.isBlank()) return
        val userId=s.me?.optString("id") ?: return
        state.update { it.copy(profileSaving=true,profileError=null) }
        profileJob=sessionScope.launch {
            var savedAny=false
            try {
                if(name!=s.me?.label()) {
                    val me=rest("/users/@me","PATCH",JSONObject().put("global_name",name)) as JSONObject
                    currentCoroutineContext().ensureActive()
                    check(me.optString("id")==userId)
                    if(state.value.me?.optString("id")!=userId) return@launch
                    state.update { it.copy(me=me) }
                    savedAny=true
                }
                if(bio!=s.profile.optString("bio").takeUnless {it=="null"}.orEmpty()) {
                    rest("/users/@me/profile","PATCH",JSONObject().put("bio",bio))
                    currentCoroutineContext().ensureActive()
                    if(state.value.me?.optString("id")!=userId) return@launch
                    state.update { it.copy(profile=JSONObject(it.profile.toString()).put("bio",bio)) }
                    savedAny=true
                }
                if(status!=s.status) {
                    NativeBridge.request(handle,JSONObject().put("op","presence").put("status",status))
                    currentCoroutineContext().ensureActive()
                    if(state.value.me?.optString("id")!=userId) return@launch
                    settings.edit().putString("status",status).apply()
                    state.update { it.copy(status=status) }
                    savedAny=true
                }
                if(state.value.me?.optString("id")==userId) {state.update {it.copy(profileSaving=false)};onSaved()}
            } catch(e: CancellationException) { throw e }
            catch(e: AuthExpiredException) { expire(e.message) }
            catch(e: Exception) {
                if(state.value.me?.optString("id")==userId) state.update {it.copy(profileSaving=false,profileError=if(savedAny) tr("一部の変更を保存できませんでした。内容を確認して再試行してください。","Some changes couldn't be saved. Check them and try again.","部分更改无法保存。请检查内容后重试。") else tr("プロフィールを保存できませんでした。内容を確認して再試行してください。","Couldn't save your profile. Check it and try again.","无法保存个人资料。请检查内容后重试。"))}
            }
        }
    }
    fun openFromNotification(id: String) {
        if(id.isEmpty() || id.length>24 || !id.all { it.isDigit() }) return
        pendingChannel=id
        if(state.value.me==null) return
        // 一度だけ試す。失敗しても次のログイン（別アカウントかもしれない）で開き直さない
        pendingChannel=null
        task {
            val channel=rest("/channels/$id") as JSONObject
            val guild=state.value.guilds.firstOrNull { it.optString("id")==channel.optString("guild_id") }
            selectGuild(guild); openChannel(channel)
        }
    }
    /** remember=false はログアウトなど、利用者の設定は変えずに止めたいとき */
    fun setPersistent(enabled: Boolean, remember: Boolean = true) {
        val app=getApplication<Application>()
        try {
            val intent=android.content.Intent(app,ConnectionService::class.java)
            if(enabled) app.startForegroundService(intent) else app.stopService(intent)
            if(remember) settings.edit().putBoolean("persistent",enabled).apply()
            state.update { it.copy(persistent=enabled) }
            updateGateway()
        } catch(e:Exception) { state.update { it.copy(error=tr("通知の接続を開始できませんでした。アプリを開いた状態で再試行してください。","Couldn't start the notification connection. Try again with the app open.","无法启动通知连接。请在打开应用的状态下重试。")) } }
    }
    /** 鳴っている着信がそのチャンネルのものなら消す（別の通話の更新では消さない） */
    private fun clearIncomingCall(channelId:String) {
        if(state.value.incomingCall?.optString("id")!=channelId) return
        state.update {it.copy(incomingCall=null)}; cancelIncomingCallNotification()
    }
    private fun canNotify(app:Application)=android.os.Build.VERSION.SDK_INT<33 || app.checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)==android.content.pm.PackageManager.PERMISSION_GRANTED
    private fun notifyMessage(message: JSONObject) {
        val s=state.value
        if(!s.persistent || message.optJSONObject("author")?.optString("id")==s.me?.optString("id")) return
        val channelId=message.optString("channel_id")
        if(foreground && s.channel?.optString("id")==channelId) return
        if(!shouldNotify(message,s)) return
        val app=getApplication<Application>()
        if(!canNotify(app)) return
        val intent=NotificationLink.openChannel(app,channelId)
        val open=android.app.PendingIntent.getActivity(app,channelId.hashCode(),intent,android.app.PendingIntent.FLAG_UPDATE_CURRENT or android.app.PendingIntent.FLAG_IMMUTABLE)
        val notification=android.app.Notification.Builder(app,"messages").setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(message.optJSONObject("author")?.label() ?: tr("メッセージ","Message","消息"))
            .setContentText(message.optString("content").ifBlank { tr("添付ファイル","Attachment","附件") }).setContentIntent(open).setAutoCancel(true).build()
        app.getSystemService(android.app.NotificationManager::class.java).notify(channelId.hashCode(),notification)
    }
    private fun notifyIncomingCall(channel:JSONObject) {
        val app=getApplication<Application>()
        if(!canNotify(app)) return
        val open=android.app.PendingIntent.getActivity(app,INCOMING_CALL_NOTIFICATION,android.content.Intent(app,MainActivity::class.java).addFlags(android.content.Intent.FLAG_ACTIVITY_SINGLE_TOP),android.app.PendingIntent.FLAG_UPDATE_CURRENT or android.app.PendingIntent.FLAG_IMMUTABLE)
        val notification=android.app.Notification.Builder(app,"incoming_calls").setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(tr("着信","Incoming call","来电")).setContentText(channel.channelLabel()).setCategory(android.app.Notification.CATEGORY_CALL)
            .setContentIntent(open).setAutoCancel(true).setTimeoutAfter(60_000).build()
        app.getSystemService(android.app.NotificationManager::class.java).notify(INCOMING_CALL_NOTIFICATION,notification)
    }
    private fun cancelIncomingCallNotification() {
        getApplication<Application>().getSystemService(android.app.NotificationManager::class.java).cancel(INCOMING_CALL_NOTIFICATION)
    }
    fun createDm(userId: String) = task {
        require(userId.isNotEmpty() && userId.all { it.isDigit() }) { "ユーザーIDを入力してください" }
        val channel=rest("/users/@me/channels","POST",JSONObject().put("recipient_id",userId)) as JSONObject
        refreshHome(); selectGuild(null); openChannel(channel)
    }
    /** 反映は Gateway の MESSAGE_REACTION_ADD / REMOVE で行う */
    fun react(message: JSONObject, emoji: String) = task {
        rest(reactionPath(message,emoji),"PUT",JSONObject())
    }
    /** 付いているリアクションを押したとき。自分が付けていれば外し、なければ付ける */
    fun togglePollVote(message:JSONObject,answerId:Int) {
        val channel=message.optString("channel_id"); val id=message.optString("id")
        val key="$channel:$id"; val poll=message.optJSONObject("poll") ?: return
        val results=poll.optJSONObject("results") ?: return
        if(results.optBoolean("is_finalized") || key in state.value.pendingPollVotes) return
        val expiry=poll.nonNull("expiry")?.let { runCatching { java.time.OffsetDateTime.parse(it).toInstant() }.getOrNull() }
        if(expiry!=null && !expiry.isAfter(java.time.Instant.now())) return
        if(poll.optJSONArray("answers")?.objects().orEmpty().none {it.optInt("answer_id")==answerId}) return
        val selected=results.optJSONArray("answer_counts")?.objects().orEmpty().filter {it.optBoolean("me_voted")}.map {it.optInt("id")}.toMutableList()
        if(answerId in selected) selected.remove(answerId) else { if(!poll.optBoolean("allow_multiselect")) selected.clear(); selected.add(answerId) }
        state.update {it.copy(pendingPollVotes=it.pendingPollVotes+key)}
        val session=handle
        task {
            try {
                rest("/channels/$channel/polls/$id/answers/@me","PUT",JSONObject().put("answer_ids",JSONArray(selected)))
                val fresh=rest("/channels/$channel/messages/$id") as JSONObject
                if(session==handle) state.update { old -> old.copy(messages=old.messages.map { current ->
                    if(current.optString("id")==id && current.optString("channel_id")==channel) fresh else current
                }) }
            } finally { if(session==handle) state.update {it.copy(pendingPollVotes=it.pendingPollVotes-key)} }
        }
    }

    fun toggleReaction(message: JSONObject, reaction: JSONObject) = task {
        val emoji=reaction.optJSONObject("emoji") ?: return@task
        val key=emoji.nonNull("id")?.let { "${emoji.optString("name")}:$it" } ?: emoji.optString("name")
        rest(reactionPath(message,key),if(reaction.optBoolean("me")) "DELETE" else "PUT",if(reaction.optBoolean("me")) null else JSONObject())
    }
    private fun reactionPath(message:JSONObject,emoji:String):String {
        val encoded=encodePathSegment(emoji)
        return "/channels/${message.getString("channel_id")}/messages/${message.getString("id")}/reactions/$encoded/@me"
    }
    fun logout() {
        clearTyping();typingTracker.reset()
        restoreJob?.cancel(); restoreJob=null; pauseJob?.cancel(); pauseJob=null; gatewayPaused=false
        pendingChannel=null; resumePersistentOnForeground=false
        val app=getApplication<Application>()
        app.stopService(android.content.Intent(app,CallService::class.java)); setPersistent(false,remember=false); historyJob?.cancel(); channelsJob?.cancel(); profileJob?.cancel(); messageCache.clear()
        tokenGate.invalidateAndClear { store.clear() }
        app.getSystemService(android.app.NotificationManager::class.java).cancelAll()
        // このセッションで動いている処理を止める（ログアウト後に古い結果で画面やトークンを書き換えない）
        sessionScope.cancel(); sessionScope=newSessionScope()
        val old=handle; handle=NativeBridge.create(); NativeBridge.destroy(old)
        state.value=ChatState(status=state.value.status)
    }
    override fun onCleared() { NativeBridge.destroy(handle) }
}

/** メッセージを覚えておくチャンネルの数と、1 チャンネルあたりのメッセージ数（巡回しても使うメモリが増え続けないように） */
internal const val MESSAGE_CACHE_CHANNELS=20
internal const val MESSAGE_CACHE_PER_CHANNEL=100
/** 一覧の変更が続いたときに、まとめて 1 回で取り直すための待ち時間 */
private const val LIST_REFRESH_DELAY=2_000L
/** 開いているチャンネルで覚えておくメッセージの上限。新しいメッセージが届き続けても増え続けないように */
internal const val MESSAGE_LIMIT=500

/** ID 順の一覧に 1 件入れる（同じ ID は置き換える）。上限を超えたら古いものから捨てる */
internal fun upsertMessage(list:List<JSONObject>,message:JSONObject,limit:Int=MESSAGE_LIMIT):List<JSONObject> {
    val id=message.optString("id"); val key=id.padStart(20,'0')
    val out=ArrayList<JSONObject>(list.size+1)
    list.filterTo(out) { it.optString("id")!=id }
    // 届くのはたいてい最新のものなので、後ろから入れる位置を探す
    var index=out.size
    while(index>0 && out[index-1].optString("id").padStart(20,'0')>key) index--
    out.add(index,message)
    return if(out.size>limit) out.subList(out.size-limit,out.size).toList() else out
}

/** URL の一部に入れられるようにする。デスクトップ（src/net/rest.rs の encode）と同じく、英数字と - _ . ~ 以外はすべて %XX にする */
internal fun encodePathSegment(s:String):String {
    val out=StringBuilder()
    for(b in s.toByteArray(Charsets.UTF_8)) {
        val c=(b.toInt() and 0xff).toChar()
        if(c in 'A'..'Z' || c in 'a'..'z' || c in '0'..'9' || c=='-' || c=='_' || c=='.' || c=='~') out.append(c)
        else out.append('%').append(String.format(java.util.Locale.ROOT,"%02X",b.toInt() and 0xff))
    }
    return out.toString()
}

/** ミュート中か（期限つきのミュートは期限を過ぎていれば解けている） */
private fun JSONObject.mutedNow():Boolean {
    if(!optBoolean("muted")) return false
    val end=optJSONObject("mute_config")?.nonNull("end_time") ?: return true
    return runCatching { java.time.OffsetDateTime.parse(end).toInstant().isAfter(java.time.Instant.now()) }.getOrDefault(true)
}
/** user_guild_settings に従って通知するか。通知は DM と自分宛てのメンションに限る */
internal fun shouldNotify(message:JSONObject,s:ChatState):Boolean {
    val me=s.me?.optString("id") ?: return false
    val channelId=message.optString("channel_id")
    val guildId=message.nonNull("guild_id")
    // guild_id のないメッセージは DM。新しい DM は CHANNEL_CREATE 後の一覧更新より先に届くので一覧では判定しない
    val dm=guildId==null
    val guild=s.guildSettings[guildId ?: ""]
    val override=guild?.optJSONArray("channel_overrides")?.objects()?.firstOrNull { it.optString("channel_id")==channelId }
    if(override?.mutedNow()==true) return false
    if(dm) return true
    if(guild?.mutedNow()==true) return false
    // 0=すべて 1=メンションのみ 2=なし 3=上位の設定に従う
    val level=override?.optInt("message_notifications",3)?.takeIf { it!=3 } ?: guild?.optInt("message_notifications",3) ?: 3
    if(level==2) return false
    if(message.optJSONArray("mentions")?.objects()?.any { it.optString("id")==me }==true) return true
    return message.optBoolean("mention_everyone") && guild!=null && !guild.optBoolean("suppress_everyone")
}
/** リアクションの増減をメッセージへ反映した新しい JSON を返す */
internal fun applyReaction(message:JSONObject,emoji:JSONObject,added:Boolean,mine:Boolean):JSONObject {
    val copy=JSONObject(message.toString())
    val list=copy.optJSONArray("reactions")?.objects().orEmpty().toMutableList()
    fun same(r:JSONObject):Boolean { val e=r.optJSONObject("emoji") ?: return false; val id=emoji.nonNull("id"); return if(id!=null) e.nonNull("id")==id else e.optString("name")==emoji.optString("name") }
    val index=list.indexOfFirst(::same)
    if(added) {
        if(index<0) list+=JSONObject().put("emoji",emoji).put("count",1).put("me",mine)
        else list[index]=JSONObject(list[index].toString()).put("count",list[index].optInt("count")+1).put("me",list[index].optBoolean("me")||mine)
    } else if(index>=0) {
        val count=list[index].optInt("count")-1
        if(count<=0) list.removeAt(index) else list[index]=JSONObject(list[index].toString()).put("count",count).put("me",list[index].optBoolean("me")&&!mine)
    }
    copy.put("reactions",JSONArray(list))
    return copy
}

/** Apply a poll gateway event only when the server supplied a known count snapshot. */
internal fun applyPollVote(message:JSONObject,answerId:Int,added:Boolean,mine:Boolean):JSONObject {
    val copy=JSONObject(message.toString()); val poll=copy.optJSONObject("poll") ?: return message
    val results=poll.optJSONObject("results") ?: return message
    if(results.optBoolean("is_finalized") || poll.optJSONArray("answers")?.objects().orEmpty().none {it.optInt("answer_id")==answerId}) return message
    val counts=results.optJSONArray("answer_counts") ?: JSONArray().also {results.put("answer_counts",it)}
    var count=counts.objects().firstOrNull {it.optInt("id")==answerId}
    if(count==null) {
        if(!added) return message
        count=JSONObject().put("id",answerId).put("count",0).put("me_voted",false)
        counts.put(count)
    }
    if(mine && count.optBoolean("me_voted")==added) return message
    count.put("count",(count.optLong("count")+if(added) 1 else -1).coerceAtLeast(0))
    if(mine) count.put("me_voted",added)
    return copy
}
