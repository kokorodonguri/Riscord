package io.github.kokorodonguri.riscord

import android.os.Bundle
import android.content.Intent
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.*
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveableStateHolder
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Modifier
import androidx.compose.ui.Alignment
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.*
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import org.json.JSONObject

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState:Bundle?) {
        super.onCreate(savedInstanceState)
        NativeBridge.setLanguage(currentLang.code)
        enableEdgeToEdge(statusBarStyle=SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),navigationBarStyle=SystemBarStyle.dark(android.graphics.Color.TRANSPARENT))
        // 回転などで作り直されたときは、開いた通知のチャンネルへ戻さない（新しい通知は onNewIntent で受ける）
        if(savedInstanceState==null) NotificationLink.channelId(intent)?.let {(application as RiscordApplication).chatModel.openFromNotification(it)}
        setContent {RiscordTheme {Riscord((application as RiscordApplication).chatModel)}}
    }
    override fun onNewIntent(intent:Intent) {
        super.onNewIntent(intent);setIntent(intent)
        NotificationLink.channelId(intent)?.let {(application as RiscordApplication).chatModel.openFromNotification(it)}
    }
}
// MainActivity はランチャーから開くため exported。他のアプリも Intent を送れるので、通知のタップだと確かめてからチャンネルを開く。
// 通知の PendingIntent にだけ、このプロセスで作った推測できない合言葉を入れる。プロセスが作り直されると古い通知の
// 合言葉は合わなくなり、そのタップではアプリを開くだけになる
internal object NotificationLink {
    private const val EXTRA_CHANNEL="channel_id"
    private const val EXTRA_TOKEN="riscord_notification_token"
    private val token:String=ByteArray(32).also {java.security.SecureRandom().nextBytes(it)}.joinToString("") {"%02x".format(it)}
    fun openChannel(context:android.content.Context,channelId:String):Intent=
        Intent(context,MainActivity::class.java).putExtra(EXTRA_CHANNEL,channelId).putExtra(EXTRA_TOKEN,token).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP)
    fun channelId(intent:Intent?):String? {
        if(intent==null) return null
        // 他のアプリが壊れた extras を送ってきても落ちないようにする
        return try {
            val given=intent.getStringExtra(EXTRA_TOKEN) ?: return null
            if(!java.security.MessageDigest.isEqual(given.toByteArray(),token.toByteArray())) return null
            intent.getStringExtra(EXTRA_CHANNEL)
        } catch(e:RuntimeException) { null }
    }
}
@Composable internal fun RiscordTheme(content:@Composable ()->Unit) {
    MaterialTheme(colorScheme=darkColorScheme(primary=MobileAccent,onPrimary=Color.White,primaryContainer=Color(0xff282c50),background=MobileBackground,surface=MobilePanel,surfaceVariant=MobileRaised,onSurface=Color(0xfff1f1f4),onSurfaceVariant=MobileMuted),content=content)
}
@OptIn(ExperimentalMaterial3Api::class)
@Composable fun Riscord(model:ChatModel) {
    val s by model.state.collectAsStateWithLifecycle()
    val context=LocalContext.current
    val screens=rememberSaveableStateHolder()
    var attachmentChannel by rememberSaveable {mutableStateOf<String?>(null)}
    var attachmentOwner by rememberSaveable {mutableStateOf<String?>(null)}
    val attachmentPicker=rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) {uri->
        val channel=attachmentChannel;val owner=attachmentOwner
        attachmentChannel=null;attachmentOwner=null
        if(uri!=null && channel!=null && owner!=null) model.stageAttachment(uri,channel,owner)
    }
    // マイク許可を待っている通話先。Activity が作り直されても残るよう文字列で持つ
    var pendingVoiceChannel by rememberSaveable {mutableStateOf<String?>(null)}
    var pendingVoiceGuild by rememberSaveable {mutableStateOf<String?>(null)}
    val micPermission=rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {allowed->
        val channel=pendingVoiceChannel?.let {runCatching {JSONObject(it)}.getOrNull()}
        if(allowed && channel!=null) model.joinVoice(channel,pendingVoiceGuild)
        pendingVoiceChannel=null;pendingVoiceGuild=null
    }
    val onVoice:(JSONObject,String?)->Unit={channel,guild->
        if(context.checkSelfPermission(android.Manifest.permission.RECORD_AUDIO)==android.content.pm.PackageManager.PERMISSION_GRANTED) model.joinVoice(channel,guild)
        else {pendingVoiceChannel=channel.toString();pendingVoiceGuild=guild;micPermission.launch(android.Manifest.permission.RECORD_AUDIO)}
    }
    val notificationPermission=rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {allowed->if(allowed) model.setPersistent(true) else model.notificationPermissionDenied()}
    val notifications:()->Unit={
        if(!s.persistent&&android.os.Build.VERSION.SDK_INT>=33&&context.checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)!=android.content.pm.PackageManager.PERMISSION_GRANTED) notificationPermission.launch(android.Manifest.permission.POST_NOTIFICATIONS)
        else model.setPersistent(!s.persistent)
    }
    var account by rememberSaveable {mutableStateOf(false)}
    var profile by rememberSaveable {mutableStateOf(false)}
    var logout by rememberSaveable {mutableStateOf(false)}
    var callControls by rememberSaveable {mutableStateOf(false)}
    BackHandler(s.channel!=null) {model.back()}
    Surface(Modifier.fillMaxSize(),color=MobileBackground) {
        Column(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing).imePadding()) {
            s.error?.let {error->Surface(Modifier.semantics {liveRegion=LiveRegionMode.Polite},color=Color(0xff40212b)) {
                Row(Modifier.fillMaxWidth().padding(start=14.dp),verticalAlignment=Alignment.CenterVertically) {
                    Text(error,Modifier.weight(1f).padding(vertical=10.dp),color=Color(0xffffc6cb),fontSize=12.sp)
                    MobileIconButton(Glyph.Close,tr("エラーを閉じる","Dismiss error","关闭错误提示"),model::dismissError)
                }
            }}
            if(s.me==null&&s.restoring) {
                Column(Modifier.fillMaxSize().padding(24.dp),verticalArrangement=Arrangement.spacedBy(16.dp,Alignment.CenterVertically),horizontalAlignment=Alignment.CenterHorizontally) {
                    CircularProgressIndicator(color=MobileAccent)
                    Text(statusLabel(s.connection),color=MobileMuted,fontSize=14.sp)
                    TextButton(onClick=model::cancelRestore) {Text(tr("別のアカウントでログイン","Log in with a different account","使用其他账号登录"))}
                }
            } else if(s.me==null) {
                Row(Modifier.fillMaxWidth().padding(horizontal=20.dp,vertical=12.dp),verticalAlignment=Alignment.CenterVertically,horizontalArrangement=Arrangement.spacedBy(10.dp)) {
                    MobileIcon(Glyph.Chat,tint=MobileAccent);Text("Riscord",fontSize=20.sp,fontWeight=FontWeight.Bold)
                }
                if(s.loading||s.loginBusy) LinearProgressIndicator(Modifier.fillMaxWidth())
                LoginScreen(s,model)
            } else {
                if(s.voiceChannel!=null) Surface(color=Color(0xff15372b),onClick={callControls=true}) {
                    Row(Modifier.fillMaxWidth().heightIn(min=48.dp).padding(start=14.dp),verticalAlignment=Alignment.CenterVertically,horizontalArrangement=Arrangement.spacedBy(8.dp)) {
                        MobileIcon(Glyph.Phone,tint=Color(0xff7ce0aa),modifier=Modifier.size(18.dp))
                        Text(statusLabel(s.voiceStatus),Modifier.weight(1f),fontSize=13.sp,fontWeight=FontWeight.SemiBold,color=Color(0xffa1efbf))
                        MobileIconButton(if(s.mute) Glyph.Mute else Glyph.Mic,if(s.mute) tr("ミュートを解除","Unmute","取消静音") else tr("マイクをミュート","Mute microphone","麦克风静音"),{model.voiceFlags(!s.mute,s.deaf)},tint=Color(0xffa1efbf))
                        MobileIconButton(Glyph.Close,tr("通話を切断","Leave call","挂断通话"),model::leaveVoice,tint=Color(0xffffa5ad))
                    }
                }
                Box(Modifier.weight(1f)) {
                    if(s.channel==null) screens.SaveableStateProvider("home") {MobileHome(s,model,{account=true},notifications,onVoice)}
                    else screens.SaveableStateProvider("chat-${s.channel!!.optString("id")}") {MobileChat(s,model,onVoice) {channel->attachmentChannel=channel;attachmentOwner=s.me?.optString("id");attachmentPicker.launch(arrayOf("*/*"))}}
                }
            }
        }
    }
    if(account) ModalBottomSheet(onDismissRequest={account=false},containerColor=MobileRaised) {
        Column(Modifier.fillMaxWidth().padding(horizontal=16.dp).padding(bottom=28.dp)) {
            Row(Modifier.padding(12.dp),verticalAlignment=Alignment.CenterVertically,horizontalArrangement=Arrangement.spacedBy(14.dp)) {
                MobileAvatar(s.me ?: JSONObject(),52.dp)
                Column {Text(s.me?.label().orEmpty(),fontSize=21.sp,fontWeight=FontWeight.Bold);Text(statusLabel(s.connection),fontSize=12.sp,color=MobileMuted)}
            }
            SheetAction(Glyph.Edit,tr("プロフィールを編集","Edit profile","编辑个人资料"),{account=false;profile=true;model.loadMyProfile()})
            SheetAction(Glyph.Bell,if(s.persistent) tr("バックグラウンド通知をオフ","Turn off background notifications","关闭后台通知") else tr("バックグラウンド通知をオン","Turn on background notifications","开启后台通知"),notifications)
            Text(tr("オンにすると、アプリを開いていない間も接続を維持します。","When on, Riscord stays connected while the app isn't open.","开启后，即使没有打开应用，Riscord 也会保持连接。"),Modifier.padding(horizontal=12.dp,vertical=8.dp),fontSize=12.sp,color=MobileMuted)
            HorizontalDivider(Modifier.padding(vertical=8.dp),color=Color.White.copy(alpha=.06f))
            SheetAction(Glyph.Logout,tr("ログアウト","Log out","登出"),{account=false;logout=true},danger=true)
        }
    }
    if(profile) ProfileEditor(s,model,{profile=false})
    if(logout) AlertDialog(onDismissRequest={logout=false},title={Text(tr("ログアウト","Log out","登出"))},text={Text(tr("保存したログイン情報をこの端末から削除します。","Removes your saved login from this device.","从此设备删除已保存的登录信息。"))},confirmButton={TextButton(onClick={logout=false;model.logout()}) {Text(tr("ログアウト","Log out","登出"),color=MaterialTheme.colorScheme.error)}},dismissButton={TextButton(onClick={logout=false}) {Text(tr("キャンセル","Cancel","取消"))}})
    s.incomingCall?.let {channel->AlertDialog(onDismissRequest=model::dismissCall,properties=DialogProperties(dismissOnClickOutside=false),title={Text(tr("着信","Incoming call","来电"))},text={Text(channel.channelLabel())},confirmButton={TextButton(onClick={onVoice(channel,null)}) {Text(tr("応答","Answer","接听"))}},dismissButton={TextButton(onClick=model::dismissCall) {Text(tr("拒否","Decline","拒绝"))}})}
    if(callControls&&s.voiceChannel!=null) ModalBottomSheet(onDismissRequest={callControls=false},containerColor=MobileRaised) {
        Column(Modifier.fillMaxWidth().padding(horizontal=20.dp).padding(bottom=24.dp),verticalArrangement=Arrangement.spacedBy(12.dp)) {
            Text(statusLabel(s.voiceStatus),fontSize=24.sp,fontWeight=FontWeight.Bold)
            SheetAction(if(s.mute) Glyph.Mute else Glyph.Mic,if(s.mute) tr("マイクのミュートを解除","Unmute microphone","取消麦克风静音") else tr("マイクをミュート","Mute microphone","麦克风静音"),{model.voiceFlags(!s.mute,s.deaf)})
            SheetAction(Glyph.Speaker,if(s.deaf) tr("通話の音声を戻す","Undeafen","恢复通话声音") else tr("通話の音声を消音","Deafen","关闭通话声音"),{model.voiceFlags(s.mute,!s.deaf)})
            SheetAction(Glyph.Phone,if(s.speaker) tr("受話口に切り替え","Switch to earpiece","切换到听筒") else tr("スピーカーに切り替え","Switch to speaker","切换到扬声器"),{model.speaker(!s.speaker)})
            Button(onClick={model.leaveVoice();callControls=false},colors=ButtonDefaults.buttonColors(containerColor=Color(0xffd53f52)),modifier=Modifier.fillMaxWidth().height(52.dp)) {Text(tr("通話を切断","Leave call","挂断通话"))}
        }
    }
}
@OptIn(ExperimentalMaterial3Api::class)
@Composable private fun ProfileEditor(s:ChatState,model:ChatModel,onDismiss:()->Unit) {
    var name by rememberSaveable {mutableStateOf(s.me?.label().orEmpty())}
    var bio by rememberSaveable {mutableStateOf("")}
    var bioLoaded by rememberSaveable {mutableStateOf(false)}
    var status by rememberSaveable {mutableStateOf(s.status)}
    // 読み込んだ自己紹介は一度だけ入れる（作り直し後に編集中の文を上書きしない）
    LaunchedEffect(s.profile) {s.profile?.let {if(!bioLoaded) {bio=it.nonNull("bio").orEmpty();bioLoaded=true}}}
    val saving by rememberUpdatedState(s.profileSaving)
    val sheetState=rememberModalBottomSheetState(confirmValueChange={it!=SheetValue.Hidden || !saving})
    ModalBottomSheet(onDismissRequest={if(!s.profileSaving) onDismiss()},sheetState=sheetState,containerColor=MobileRaised,modifier=Modifier.imePadding()) {
        Column(Modifier.fillMaxWidth().fillMaxHeight(.85f).padding(horizontal=20.dp)) {
            Row(Modifier.fillMaxWidth(),verticalAlignment=Alignment.CenterVertically) {
                Text(tr("プロフィール","Profile","个人资料"),Modifier.weight(1f),fontSize=23.sp,fontWeight=FontWeight.Bold)
                TextButton(onClick={model.saveProfile(name,bio,status,onDismiss)},enabled=s.profile!=null&&name.isNotBlank()&&!s.profileSaving) {Text(if(s.profileSaving) tr("保存中…","Saving…","正在保存…") else tr("保存","Save","保存"))}
            }
            s.profileError?.let {Text(it,Modifier.fillMaxWidth().padding(vertical=8.dp),color=MaterialTheme.colorScheme.error,fontSize=13.sp)}
            Column(Modifier.weight(1f).verticalScroll(rememberScrollState()),verticalArrangement=Arrangement.spacedBy(16.dp)) {
                OutlinedTextField(name,{name=it},label={Text(tr("表示名","Display name","显示名称"))},singleLine=true,enabled=!s.profileSaving,modifier=Modifier.fillMaxWidth())
                if(s.profileLoading) CircularProgressIndicator()
                else if(s.profile==null) TextButton(onClick=model::loadMyProfile) {Text(tr("再読み込み","Reload","重新加载"))}
                else OutlinedTextField(bio,{bio=it},label={Text(tr("自己紹介","About me","个人简介"))},minLines=3,maxLines=6,enabled=!s.profileSaving,modifier=Modifier.fillMaxWidth())
                Text(tr("ステータス","Status","状态"),fontSize=13.sp,color=MobileMuted)
                listOf("online" to tr("オンライン","Online","在线"),"idle" to tr("退席中","Idle","离开"),"dnd" to tr("取り込み中","Do Not Disturb","请勿打扰"),"invisible" to tr("オンライン状態を隠す","Invisible","隐身")).forEach {(value,label)->Row(Modifier.fillMaxWidth().heightIn(min=48.dp).clickable(enabled=!s.profileSaving) {status=value},verticalAlignment=Alignment.CenterVertically) {RadioButton(status==value,{status=value},enabled=!s.profileSaving);Text(label,fontSize=14.sp)}}
                Spacer(Modifier.height(24.dp))
            }
        }
    }
}
@Composable private fun LoginScreen(s:ChatState, model:ChatModel) {
    // パスワードとトークンは保存状態（Bundle）に入れない
    var email by rememberSaveable { mutableStateOf("") }; var password by remember { mutableStateOf("") }
    var code by rememberSaveable { mutableStateOf("") }; var token by remember { mutableStateOf("") }
    var tokenMode by rememberSaveable { mutableStateOf(false) }
    val secret=KeyboardOptions(keyboardType=KeyboardType.Password,autoCorrectEnabled=false)
    Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(24.dp),verticalArrangement=Arrangement.spacedBy(16.dp)) {
        Text(tr("おかえりなさい","Welcome back","欢迎回来"),style=MaterialTheme.typography.headlineMedium)
        Text(tr("Riscord は非公式のDiscordクライアントです。","Riscord is an unofficial Discord client.","Riscord 是非官方的 Discord 客户端。"),style=MaterialTheme.typography.bodySmall)
        if(s.ticket!=null) {
            OutlinedTextField(code,{code=it},label={Text(tr("認証コード・バックアップコード","Authentication or backup code","验证码或备用码"))},keyboardOptions=KeyboardOptions(autoCorrectEnabled=false),modifier=Modifier.fillMaxWidth(),singleLine=true)
        } else {
            OutlinedTextField(email,{email=it},label={Text(tr("メールアドレス","Email","邮箱"))},keyboardOptions=KeyboardOptions(keyboardType=KeyboardType.Email,autoCorrectEnabled=false),modifier=Modifier.fillMaxWidth(),singleLine=true)
            OutlinedTextField(password,{password=it},label={Text(tr("パスワード","Password","密码"))},visualTransformation=PasswordVisualTransformation(),keyboardOptions=secret,modifier=Modifier.fillMaxWidth(),singleLine=true)
        }
        Button(onClick={model.login(email,password,code);password=""}, enabled=!s.loginBusy && (s.ticket!=null && code.isNotBlank() || email.isNotBlank() && password.isNotBlank()),modifier=Modifier.fillMaxWidth()) { Text(if(s.loginBusy) tr("接続中…","Connecting…","正在连接…") else tr("ログイン","Log in","登录")) }
        HorizontalDivider()
        OutlinedButton(onClick=model::qrLogin,enabled=!s.loginBusy,modifier=Modifier.fillMaxWidth()) {Text(tr("QRコードでログイン","Log in with QR code","使用二维码登录"))}
        Text(tr("別端末のDiscordアプリで読み取って承認してください。","Scan it with the Discord app on another device and approve.","请用另一台设备上的 Discord 应用扫描并批准。"),style=MaterialTheme.typography.bodySmall)
        s.qr?.let { qr ->
            val bits=qr.getJSONArray("bits"); val size=qr.getInt("size")
            Canvas(Modifier.size(256.dp).align(Alignment.CenterHorizontally).background(Color.White)) {
                val cell=this.size.width/(size+8)
                for(y in 0 until size) for(x in 0 until size) if(bits.getBoolean(y*size+x)) drawRect(Color.Black,topLeft=androidx.compose.ui.geometry.Offset((x+4)*cell,(y+4)*cell),size=androidx.compose.ui.geometry.Size(cell+0.2f,cell+0.2f))
            }
            Text(statusLabel(s.connection))
        }
        TextButton(onClick={tokenMode=!tokenMode}) {Text(tr("詳細なログイン方法","Advanced login","高级登录"))}
        if(tokenMode) {
            Text(tr("既に持っている自分のアカウントのトークンでログインできます。トークンは他人と共有しないでください。","You can log in with your own account's token. Never share your token with anyone.","可以使用你自己账号的令牌登录。请勿与他人分享令牌。"),style=MaterialTheme.typography.bodySmall)
            OutlinedTextField(token,{token=it},label={Text(tr("アカウントトークン","Account token","账号令牌"))},visualTransformation=PasswordVisualTransformation(),keyboardOptions=secret,singleLine=true,modifier=Modifier.fillMaxWidth())
            Button(onClick={model.tokenLogin(token);token=""},enabled=token.isNotBlank()&&!s.loginBusy) {Text(tr("接続","Connect","连接"))}
        }
    }
}
