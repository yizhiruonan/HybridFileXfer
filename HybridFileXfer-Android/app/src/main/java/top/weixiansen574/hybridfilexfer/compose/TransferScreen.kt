package top.weixiansen574.hybridfilexfer.compose

import android.os.Handler
import android.os.Looper
import android.os.StatFs
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.spring
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.InsertDriveFile
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import kotlin.math.roundToInt
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import top.weixiansen574.hybridfilexfer.R
import top.weixiansen574.hybridfilexfer.core.bean.Directory
import top.weixiansen574.hybridfilexfer.core.bean.RemoteFile
import top.weixiansen574.hybridfilexfer.core.bean.TrafficInfo
import top.weixiansen574.hybridfilexfer.core.callback.TransferFileCallback
import top.weixiansen574.hybridfilexfer.droidcore.HFXServer
import top.weixiansen574.hybridfilexfer.compose.design.ArrowPreference
import top.weixiansen574.hybridfilexfer.compose.design.Button
import top.weixiansen574.hybridfilexfer.compose.design.ButtonDefaults
import top.weixiansen574.hybridfilexfer.compose.design.Card
import top.weixiansen574.hybridfilexfer.compose.design.HfxColors
import top.weixiansen574.hybridfilexfer.compose.design.Icon
import top.weixiansen574.hybridfilexfer.compose.design.NavigationBar
import top.weixiansen574.hybridfilexfer.compose.design.NavigationBarItem
import top.weixiansen574.hybridfilexfer.compose.design.OverlayDropdownPreference
import top.weixiansen574.hybridfilexfer.compose.design.Scaffold
import top.weixiansen574.hybridfilexfer.compose.design.SwitchPreference
import top.weixiansen574.hybridfilexfer.compose.design.Text
import top.weixiansen574.hybridfilexfer.compose.design.TextButton
import top.weixiansen574.hybridfilexfer.compose.design.TopAppBar

/**
 * 一次「复制 / 移动」请求。
 *
 * <p>点下按钮那一刻就把文件和方向定下来，排进队列以后即使焦点窗口换了、选择被清掉，
 * 轮到它的时候还是发当时选的那些东西（不然「排队」等于没排）。
 */
internal class TransferJob(
    val files: List<RemoteFile>,
    val move: Boolean,
    val fromLeft: Boolean,
)

/**
 * 左右双窗口文件管理器（旧版 TransferActivity 的新界面版本）。
 *
 * 左边手机、右边电脑，行样式和底部工具条参考 MT 管理器的双窗口，
 * 配色/圆角/字体跟随应用主题（Miuix），深色/Monet 下表现一致。
 */
@Composable
internal fun TransferScreen(
    server: HFXServer,
    startLocal: String,
    onClose: () -> Unit,
) {
    val colorScheme = HfxColors.current
    /** 取消提示用系统 Toast：传输页会随连接断开一起卸载，页内弹窗显示不出来 */
    val ctx = LocalContext.current
    val scope = rememberCoroutineScope()
    val main = remember { Handler(Looper.getMainLooper()) }

    // 两个窗格的起点（返回键判断"还能不能退回上级"用：回到起点就算退到底，再按才退出页面）
    val localRoot = remember { startLocal }
    val remoteRoot = remember { server.remoteHomeDir.ifEmpty { "/" } }
    var localPath by remember { mutableStateOf(startLocal) }
    var remotePath by remember { mutableStateOf(remoteRoot) }
    val localFiles = remember { mutableStateListOf<RemoteFile>() }
    val remoteFiles = remember { mutableStateListOf<RemoteFile>() }
    val localSel = remember { mutableStateListOf<String>() }
    val remoteSel = remember { mutableStateListOf<String>() }
    var loadingLocal by remember { mutableStateOf(false) }
    var loadingRemote by remember { mutableStateOf(false) }
    var busy by remember { mutableStateOf(false) }
    var statusText by remember { mutableStateOf("") }
    var message by remember { mutableStateOf("") }
    var refreshTick by remember { mutableIntStateOf(0) }
    var focusRight by remember { mutableStateOf(false) }

    var mkdirDialog by remember { mutableStateOf(false) }
    var newName by remember { mutableStateOf("") }
    // 长按项目弹出的操作菜单（复制/移动/删除/重命名/属性）
    var menuFile by remember { mutableStateOf<RemoteFile?>(null) }
    var menuLeft by remember { mutableStateOf(false) }
    var renameFile by remember { mutableStateOf<RemoteFile?>(null) }
    var renameName by remember { mutableStateOf("") }
    var propsFile by remember { mutableStateOf<RemoteFile?>(null) }
    // 滑动选块的起点：第一下滑动只选一项并记下起点，第二下滑动把起点到这一项整段选中，然后清空起点
    var localBlockStart by remember { mutableIntStateOf(-1) }
    var remoteBlockStart by remember { mutableIntStateOf(-1) }
    // 双窗口里发送/接收时的进度弹窗（和经典界面的「发送到电脑」一致）
    var xferPopup by remember { mutableStateOf(false) }
    var xferPopupSending by remember { mutableStateOf(true) }
    /** 「取消传输」的确认框（已传的部分要不要保留），见 [CancelTransferDialog] */
    var cancelConfirm by remember { mutableStateOf(false) }
    /**
     * 接收方向（电脑 → 手机）用户选了「不保留」：等这次接收真的收尾之后，
     * 把手机上没传完的文件和续传日志删掉。发送方向不用它 —— 那是电脑端自己删。
     */
    val discardReceived = remember { java.util.concurrent.atomic.AtomicBoolean(false) }
    var xferPopupName by remember { mutableStateOf("") }
    var xferPopupDone by remember { mutableLongStateOf(0L) }
    var xferPopupTotal by remember { mutableLongStateOf(0L) }
    var xferPopupChannels by remember { mutableStateOf<List<ChannelStat>>(emptyList()) }
    /** 进度条上的分段（一条通道一段，IDM 式）：来自按块真值，和主页接收进度条同一套逻辑 */
    var xferPopupSegments by remember { mutableStateOf<List<SegInfo>>(emptyList()) }
    var xferPopupPaused by remember { mutableStateOf(false) }
    // 304：数据发完之后电脑要算整文件 SHA-256（800MB 实测 1~2 分钟）。这段时间界面必须有个说法，
    // 否则就是"791.0 MB / 800.0 MB · 0 KB/s"一动不动，用户以为是卡死（实测被当成 bug 报上来）。
    var xferPopupWaiting by remember { mutableStateOf(false) }
    /** 这次只传一个文件：进度条可以按 SendRanges 的真实分段画（多文件时退回等分近似） */
    var xferPopupSingleFile by remember { mutableStateOf(false) }
    /** 305：断点续传时接收端已经有的字节数（进度基线，不然进度条从 0 开始涨） */
    var xferPopupResumeBase by remember { mutableLongStateOf(0L) }
    /** 已经发完的通道名（onChannelComplete 回调），用来判断"数据阶段结束" */
    val xferPopupDoneNames = remember { HashSet<String>() }
    /**
     * 校验阶段（数据传完、两端在算整文件 SHA-256）的进度。
     *
     * <p>用户的要求：校验也要看得见进度，直接复用传输那条总进度条 ——
     * 传输完进度归零，同一条进度条接着画校验的百分比，不再是一句"等待电脑校验…"干等。
     */
    /** 进度条上要显示的总量：传输阶段是文件大小，校验阶段是待校验的字节数 */
    var xferPopupTotalShown by remember { mutableLongStateOf(0L) }
    /** 校验百分比；-1 表示当前不在校验 */
    var xferPopupVerifyPercent by remember { mutableIntStateOf(-1) }
    /** 上一批还没传完时又点了复制/移动：按点击顺序排在这里，见 startTransfer / drainPendingJobs */
    val pendingJobs = remember { ArrayDeque<TransferJob>() }
    /**
     * 「排队列表变了」的版本号。pendingJobs 是普通 ArrayDeque，不是 Compose 状态，
     * 光往里加东西面板不会重组 —— 进度窗口里那段「任务队列」就永远停在第一次画的样子。
     * 所以入队、出队、取消排队各 +1，面板靠读它来刷新。
     */
    var queueVersion by remember { mutableIntStateOf(0) }
    /**
     * 正在传的这一批。队列面板第 1 行要显示它自己的文件名，不能拿 xferPopupName ——
     * 那个字段传的是「当前正在上传的那个文件」的回调值，单文件时是文件名，
     * 多文件/文件夹时会变成路径，画在队列里又长又不像队列。
     */
    var currentJob by remember { mutableStateOf<TransferJob?>(null) }
    /** 中断收尾时加一，让外面把队列里的下一批接上（onIncomplete 在匿名对象里，够不到局部函数） */
    var drainTick by remember { mutableIntStateOf(0) }

    fun toast(text: String) {
        main.post { message = text }
    }

    suspend fun loadLocal(path: String) {
        loadingLocal = true
        val result = withContext(Dispatchers.IO) { runCatching { server.listLocalFiles(path) ?: emptyList() } }
        loadingLocal = false
        localSel.clear()
        localFiles.clear()
        result.onSuccess { list ->
            localPath = path
            localFiles.addAll(list.sortedWith(compareByDescending<RemoteFile> { it.isDirectory }.thenBy { it.name.lowercase() }))
        }.onFailure { toast("读取手机目录失败：" + it.message) }
    }

    suspend fun loadRemote(path: String) {
        loadingRemote = true
        val result = withContext(Dispatchers.IO) { runCatching { server.listClientFiles(path) ?: emptyList() } }
        loadingRemote = false
        remoteSel.clear()
        remoteFiles.clear()
        result.onSuccess { list ->
            remotePath = path
            remoteFiles.addAll(list.sortedWith(compareByDescending<RemoteFile> { it.isDirectory }.thenBy { it.name.lowercase() }))
        }.onFailure { toast("读取电脑目录失败：" + it.message) }
    }

    // 返回键：先关弹窗/菜单 → 焦点窗格退回上级目录 → 取消该窗格的多选 → 最后才退出传输页
    //
    // 用户反馈「在双窗口里打开文件夹后按返回，应该退回上级目录，而不是回到主页」：
    // 以前返回键只看弹窗和选择，进到子目录以后按返回直接退出整个页面，等于"一层都退不了"。
    // （放在 loadLocal/loadRemote 之后：Kotlin 的局部函数不能先用后声明）
    androidx.activity.compose.BackHandler(enabled = true) {
        // 焦点窗格还能不能往上退：已经在起点目录（手机是起始目录、电脑是对方的主目录）就不算，
        // 再按一次返回才退出页面（和底部工具条的「↑ 上级」行为一致）
        val focusPath = if (focusRight) remotePath else localPath
        val focusRoot = if (focusRight) remoteRoot else localRoot
        // 比路径要去掉末尾的分隔符：电脑端主目录带不带结尾的反斜杠都见过
        // （`...\HybridFileXfer\` 与 `...\HybridFileXfer`），直接比字符串会把"已经在起点"
        // 判成"还能往上"，于是返回键一路往上爬（实测从 HybridFileXfer 爬到 C:\Users\nil 还停不下来）
        val focusUp =
            if (normalizePath(focusPath) != normalizePath(focusRoot)) parentOf(focusPath) else null
        when {
            menuFile != null -> menuFile = null
            renameFile != null -> renameFile = null
            propsFile != null -> propsFile = null
            mkdirDialog -> mkdirDialog = false
            message.isNotEmpty() -> message = ""
            // 打开了文件夹：返回 = 回上级目录（loadXxx 里会顺手清掉选择）
            focusUp != null -> scope.launch { if (focusRight) loadRemote(focusUp) else loadLocal(focusUp) }
            focusRight && remoteSel.isNotEmpty() -> {
                remoteSel.clear()
                remoteBlockStart = -1
            }
            !focusRight && localSel.isNotEmpty() -> {
                localSel.clear()
                localBlockStart = -1
            }
            else -> onClose()
        }
    }

    LaunchedEffect(refreshTick) {
        loadLocal(localPath)
        loadRemote(remotePath)
    }

    fun callback(isUpload: Boolean): TransferFileCallback = object : TransferFileCallback {
        // onFileUploading / onFileDownloading 是按"块"回调的（1MiB 一块，80MB/s 就是每秒 80 次），
        // 每次都往主线程 post 一次会把消息队列堵满、界面卡顿。文件名只在换文件时变，比一下再投递。
        private val shownName = java.util.concurrent.atomic.AtomicReference("")

        private fun showName(path: String?) {
            val value = path ?: ""
            if (shownName.getAndSet(value) == value) return
            main.post { xferPopupName = value }
        }

        override fun onFileUploading(iName: String?, path: String?, targetSize: Long, totalSize: Long) {
            showName(path)
        }

        override fun onFileDownloading(iName: String?, path: String?, targetSize: Long, totalSize: Long) {
            showName(path)
        }

        override fun onSpeedInfo(trafficInfoList: List<TrafficInfo>?) {
            // 进度条不再吃这个每秒采样：它给的是"这一秒的流量"，两次采样之间只能拿速率去猜，
            // 猜不准就是"每秒回跳一格"。现在改成下面 LaunchedEffect 里 100ms 一次读累计真值，
            // 和接收方向（HfxApp 每 50ms 读按块统计的 done）同一套口径。
            // 这个回调保留空实现，别把接口删了 —— 通知栏/统计以后还要用。
        }

        override fun onResumeSkipped(bytes: Long) {
            main.post {
                xferPopupResumeBase = bytes
                xferPopupDone = bytes
            }
        }

        override fun onChannelComplete(iName: String?, traffic: Long, time: Long) {
            val key = iName ?: ""
            // 只记名字（"各通道进度"那一行要显示「已完成」）。
            // 别在这里切到校验阶段：**所有通道 EOF ≠ 数据发完**。
            // 慢通道会被判"没活"提前收工，它那段块这时可能正被别的通道抢着发；
            // 更早的写法还比过「已收工数 >= 通道数」，而通道数会因为收工的通道被摘掉而变小，
            // 于是传到一半就跳进校验（用户报的「还没发完就切校验」）。
            // 数据阶段结束一律看按块真值（下面的 done >= total），见定时循环里的注释。
            main.post { xferPopupDoneNames.add(key) }
        }

        override fun onChannelError(iName: String?, errorType: Int, message: String?) {
            // 用户主动取消时通道是我们自己关掉的，收尾异常不该报成"通道错误"；
            // 一条通道被别的通道拖停（INTERRUPT）也只是结果，不是错误。
            // isPeerCancelled：电脑端点「取消→保留进度」是先 shutdown 传输通道再发 CANCEL，
            // 手机端的写异常往往比 CANCEL 帧早到，光看 isTransferCancelled 会漏掉这个窗口，
            // 于是弹一条「通道错误：java.nio.channels.ClosedChannelException」（真机复现过）。
            if (server.isTransferCancelled() || server.isPeerCancelled()
                || errorType == TransferFileCallback.ERROR_TYPE_INTERRUPT) return
            toast("通道错误：" + (message ?: ""))
        }

        override fun onReadFileError(message: String?) {
            toast("读取失败：" + (message ?: ""))
        }

        override fun onWriteFileError(message: String?) {
            toast("写入失败：" + (message ?: ""))
        }

        override fun onComplete(isUpload: Boolean, traffic: Long, time: Long) {
            // 真正的收尾（移动的删除、刷新）由调用处的协程统一做
            main.post {
                statusText = ""
                // 先把进度条补满再关，避免"进度条没走完就显示复制完成"
                if (xferPopupTotal > 0) xferPopupDone = xferPopupTotal
                GlobalTransferOverlay.reportSend(null)
                scope.launch {
                    kotlinx.coroutines.delay(450)
                    xferPopup = false
                }
            }
        }

        override fun onIncomplete() {
            main.post {
                busy = false
                statusText = ""
                xferPopup = false
                xferPopupWaiting = false
                GlobalTransferOverlay.reportSend(null)
                // 取消和真中断要分开显示：取消是用户自己点的（或电脑端点的），别写成"传输中断"。
                // 电脑端取消要按对端实际选择说清楚：
                //   * 普通 CANCEL（电脑保留进度）：旧句「已传部分保留、可续传」；
                //   * CANCEL_DISCARD（电脑未保留已收到部分）：新句「下次需重新发送、
                //     手机原文件不受影响」。发件端只读通知选文案，绝不删除源文件。
                message = when {
                    server.isPeerCancelledWithDiscard() ->
                        ctx.getString(R.string.share_peer_cancelled_discarded)
                    server.isPeerCancelled() -> ctx.getString(R.string.share_peer_cancelled)
                    server.isTransferCancelled() -> "已取消传输"
                    else -> "传输中断"
                }
                // 这一批中断了：队列里还有就走 drainTick，接着发下一批
                // （这里在匿名对象里，局部函数还没声明到，所以用 tick 让外面的 effect 去 drain）
                drainTick++
            }
        }
    }

    /** 真的开一批（以前 startTransfer 的正文，原样搬过来） */
    fun runTransfer(job: TransferJob) {
        val files = job.files
        val move = job.move
        val fromLeft = job.fromLeft
        busy = true
        currentJob = job
        // 新一批传输：清掉上一批“用户已关闭进度窗”的抑制，允许浮窗按正常规则显示。
        top.weixiansen574.hybridfilexfer.ProgressWindowPolicy.beginNewTransfer()
        statusText = if (move) "正在移动…" else "正在复制…"
        xferPopupSending = fromLeft
        xferPopupName = ""
        xferPopupDone = 0
        xferPopupTotal = files.sumOf { if (it.size > 0) it.size else 0L }
        xferPopupChannels = emptyList()
        xferPopupSegments = emptyList()
        xferPopupPaused = false
        // 上一次传输的完成通道表必须清掉，否则新传输还没发就先显示"已完成"
        xferPopupWaiting = false
        xferPopupDoneNames.clear()
        xferPopupSingleFile = files.size == 1 && !files[0].isDirectory
        xferPopupResumeBase = 0
        xferPopup = true
        scope.launch(Dispatchers.IO) {
            try {
                val localDir = Directory(localPath, Directory.getCurrentFileSystem())
                val remoteDir = Directory(remotePath, server.remoteFileSystem)
                if (fromLeft) {
                    server.sendFilesToRemote(files, localDir, remoteDir, callback(true))
                } else {
                    server.sendFilesToShelf(files, localDir, remoteDir, callback(false))
                }
                // 取消时 sendFilesToRemote/Shelf 是正常返回的，靠这个标志区分
                val cancelled = server.isTransferCancelled()
                // 其中「电脑端点的取消」单独拿出来：它不是本机用户的操作。
                // 普通 CANCEL 是保留进度（旧句可续传）；带 CANCEL_DISCARD 通知时
                // 必须选不保留新句，不能伪称已传部分还能续传。
                val peerCancelled = server.isPeerCancelled()
                val peerCancelledWithDiscard = server.isPeerCancelledWithDiscard()
                // 接收方向「不保留进度」：半截文件在本机，取消确认框选了不保留就在这儿删
                // （对称的做法：发送方向是电脑端收到 CANCEL_DISCARD 后自己删）
                if (cancelled && !fromLeft && discardReceived.getAndSet(false)) {
                    files.forEach { file ->
                        if (!file.isDirectory) {
                            runCatching {
                                val target = java.io.File(localDir.path, file.name)
                                target.delete()
                                top.weixiansen574.hybridfilexfer.core.ResumeJournal.remove(target.absolutePath)
                            }
                        }
                    }
                }
                // 取消的这次传输不能删源文件：不判这一下，"移动"就会在传了一半的情况下
                // 把源文件删掉
                if (move && !cancelled) {
                    files.forEach { file ->
                        if (fromLeft) server.deleteLocalFile(file.path) else server.deleteRemoteFile(file.path)
                    }
                }
                // 先把弹窗里的进度条补满、停 600ms 再关：
                // SpeedMonitor 是每秒采样一次，最后一秒的字节往往还没回调上来，
                // 直接关掉就会出现"文件传完了，可每块进度条都没满"的样子。
                main.post {
                    busy = false
                    statusText = ""
                    if (!cancelled && xferPopupTotal > 0) xferPopupDone = xferPopupTotal
                }
                kotlinx.coroutines.delay(600)
                main.post {
                    xferPopup = false
                    GlobalTransferOverlay.reportSend(null)
                    // 用户取消后这里以前无条件写"复制完成"，界面就弹「复制完成」——
                    // 实际文件只传了一半，用户还以为是电脑端的问题。
                    message = when {
                        peerCancelledWithDiscard ->
                            ctx.getString(R.string.share_peer_cancelled_discarded)
                        peerCancelled -> ctx.getString(R.string.share_peer_cancelled)
                        cancelled -> "已取消传输"
                        move -> "移动完成"
                        else -> "复制完成"
                    }
                    refreshTick++
                    // 这一批收尾了：队列里还有就接着发下一批（走 drainTick，见下面的 LaunchedEffect）
                    drainTick++
                }
            } catch (e: Throwable) {
                main.post {
                    busy = false
                    statusText = ""
                    xferPopup = false
                    GlobalTransferOverlay.reportSend(null)
                    toast((if (move) "移动失败：" else "复制失败：") + e.message)
                    drainTick++
                }
            }
        }
    }

    /**
     * 复制/移动：把焦点窗口里选中的项目送到另一个窗口的当前目录。
     *
     * <p>上一批还在传的时候又点了一次，不能就这么扔掉 —— 用户报的 BUG-1 就是这个：
     * 长按点「复制」发了任务 1，关掉进度窗口，再发任务 2，面板不弹、通知栏什么都没有。
     * 以前这里 `if (files.isEmpty() || busy) return` 一句就退了，<b>连提示都没有</b>，
     * 看起来就像 App 没反应。现在按点击顺序排队，前一批收尾后自动开下一批。
     */
    fun startTransfer(move: Boolean, fromLeft: Boolean) {
        val files = if (fromLeft) localFiles.filter { it.path in localSel }
        else remoteFiles.filter { it.path in remoteSel }
        if (files.isEmpty()) return
        val job = TransferJob(files.toList(), move, fromLeft)
        if (busy) {
            if (pendingJobs.size >= 50) {
                toast("排队太多了，等前面几批传完再点")
                return
            }
            pendingJobs.addLast(job)
            queueVersion++
            // 关掉进度窗口 ≠ 不看进度：这一下把它重新打开，让用户看到「正在传」，
            // 排队的这几批挂在窗口下半部分的「任务队列」里
            xferPopup = true
            top.weixiansen574.hybridfilexfer.ProgressWindowPolicy.reopen()
            toast("已排队（前面还有 " + pendingJobs.size + " 批），这批传完接着发")
            return
        }
        runTransfer(job)
    }

    /**
     * 一批收尾之后接着发队列里的下一批（没有就什么都不做）。
     *
     * <p>不能紧贴着上一批的尾巴就开：上一轮 sendFiles 返回后，通道上还会飘来
     * 收尾帧（RESULT / 结论帧）。下一批立刻开始读，读到的就是上一轮的帧，
     * 于是抛 "unexpected control frame while waiting for RESULT"（2026-11-15 22:47 实测：
     * 文件其实已经传过去了，但手机上会报一次复制失败）。所以先占住 busy，
     * 等 400ms 把上一轮的尾巴让过去再开。
     */
    fun drainPendingJobs() {
        if (busy) return
        val next = pendingJobs.removeFirstOrNull() ?: return
        queueVersion++
        busy = true
        scope.launch {
            kotlinx.coroutines.delay(400)
            runTransfer(next)
        }
    }

    /** 弹「取消传输」确认框（已传的部分保留还是删掉） */
    fun askCancelTransfer() {
        if (!busy) {
            return
        }
        cancelConfirm = true
    }

    /**
     * 真的取消这次传输（用户在确认框里选过了）。
     *
     * @param keep true = 保留进度：什么都不删，下次同一个文件断点续传；
     *             false = 不保留：这次没传完的部分（文件和续传记录）删掉，下次从头传。
     *             发送方向是让电脑端删（多一帧 CANCEL_DISCARD），接收方向是本机删。
     */
    fun cancelTransferNow(keep: Boolean) {
        cancelConfirm = false
        xferPopupPaused = false
        xferPopup = false
        // 用户已取消这一轮：收尾完成前也别让后台悬浮窗再弹出来。
        top.weixiansen574.hybridfilexfer.ProgressWindowPolicy.dismissCurrentTransfer()
        if (xferPopupSending) {
            // 手机 → 电脑：半截文件在电脑上，交给电脑端在收尾时删
            runCatching { server.abortTransfer(!keep) }
        } else {
            // 电脑 → 手机：半截文件在本机，让 startTransfer 收尾时删（见上面的 discardReceived）
            discardReceived.set(!keep)
            runCatching { server.abortTransfer() }
        }
        // 取消后这条连接会重建、传输页可能随即卸载，页内提示来不及显示；
        // 用系统 Toast 才能在页面切走之后还看得到。
        android.widget.Toast.makeText(
            ctx,
            if (keep) "已取消传输（保留进度，下次接着传）" else "已取消传输（未完成的部分已删除）",
            android.widget.Toast.LENGTH_SHORT,
        ).show()
    }

    /**
     * 滑动选择（按块）：
     * 第一下滑动只选中这一项并记下起点；第二下滑动选中「起点..这一项」整段，然后清空起点。
     * 下一轮滑动又是新的一块，多块并存（1→3 选 1..3，5→10 选 5..10，1..3 保留）。
     */
    fun swipeSelect(fromLeft: Boolean, index: Int) {
        val files = if (fromLeft) localFiles else remoteFiles
        val selected = if (fromLeft) localSel else remoteSel
        if (files.isEmpty() || index !in files.indices) return
        val start = if (fromLeft) localBlockStart else remoteBlockStart
        if (start < 0 || start !in files.indices) {
            selected.add(files[index].path)
            if (fromLeft) localBlockStart = index else remoteBlockStart = index
            return
        }
        val from = minOf(start, index)
        val to = maxOf(start, index)
        for (i in from..to) {
            if (files[i].path !in selected) {
                selected.add(files[i].path)
            }
        }
        if (fromLeft) localBlockStart = -1 else remoteBlockStart = -1
    }

    fun createEntry(isDir: Boolean) {
        val name = newName.trim()
        if (name.isEmpty()) return
        if (focusRight && !isDir) {
            toast("电脑端暂不支持新建空文件，请新建文件夹")
            return
        }
        scope.launch(Dispatchers.IO) {
            runCatching {
                if (!focusRight) {
                    if (isDir) server.createLocalDir(localPath, name) else createLocalFile(localPath, name)
                } else {
                    server.createRemoteDir(remotePath, name)
                }
            }.onSuccess {
                main.post {
                    mkdirDialog = false
                    newName = ""
                    refreshTick++
                }
            }.onFailure { toast("新建失败：" + it.message) }
        }
    }

    fun renameEntry(file: RemoteFile, newNameValue: String, left: Boolean) {
        val name = newNameValue.trim()
        if (name.isEmpty() || name == file.name) return
        if (!left) {
            toast("电脑端暂不支持重命名")
            return
        }
        scope.launch(Dispatchers.IO) {
            val ok = try {
                val target = java.io.File(parentOf(file.path) ?: "/", name)
                java.io.File(file.path).renameTo(target)
            } catch (e: Throwable) {
                false
            }
            main.post {
                if (ok) {
                    renameFile = null
                    refreshTick++
                } else {
                    toast("重命名失败")
                }
            }
        }
    }

    fun deleteSelected() {
        val paths = (if (focusRight) remoteSel else localSel).toList()
        if (paths.isEmpty()) return
        scope.launch(Dispatchers.IO) {
            runCatching {
                paths.forEach { p ->
                    if (focusRight) server.deleteRemoteFile(p) else server.deleteLocalFile(p)
                }
            }.onSuccess {
                main.post { refreshTick++ }
            }.onFailure { toast("删除失败：" + it.message) }
        }
    }

    Column(Modifier.fillMaxSize().background(colorScheme.surface).statusBarsPadding()) {
        // 顶栏：标题绝对居中，关闭按钮在左、电脑名在右
        Box(Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 6.dp)) {
            TextButton(text = "关闭", onClick = onClose, modifier = Modifier.align(Alignment.CenterStart))
            Text(
                "传输文件",
                fontSize = 17.sp,
                fontWeight = FontWeight.Bold,
                textAlign = TextAlign.Center,
                modifier = Modifier.align(Alignment.Center),
            )
            Text(
                server.displayName,
                fontSize = 11.sp,
                color = colorScheme.onSurfaceVariantSummary,
                modifier = Modifier.align(Alignment.CenterEnd),
            )
        }
        Row(Modifier.weight(1f).fillMaxWidth()) {
            FilePane(
                title = "手机",
                path = localPath,
                files = localFiles,
                selected = localSel,
                loading = loadingLocal,
                focused = !focusRight,
                modifier = Modifier.weight(1f),
                onFocus = { focusRight = false },
                onOpen = { p -> scope.launch { loadLocal(p) } },
                onToggle = { file -> toggle(localSel, file.path) },
                onSwipe = { index -> swipeSelect(true, index) },
                onUp = {
                    parentOf(localPath)?.let { up -> scope.launch { loadLocal(up) } }
                },
                onMenu = { file, index ->
                    focusRight = false
                    if (file.path !in localSel) {
                        localSel.clear()
                        localSel.add(file.path)
                    }
                    menuLeft = true
                    menuFile = file
                },
            )
            Box(Modifier.width(6.dp).fillMaxHeight().background(colorScheme.surface)) 
            FilePane(
                title = "电脑",
                path = remotePath,
                files = remoteFiles,
                selected = remoteSel,
                loading = loadingRemote,
                focused = focusRight,
                modifier = Modifier.weight(1f),
                onFocus = { focusRight = true },
                onOpen = { p -> scope.launch { loadRemote(p) } },
                onToggle = { file -> toggle(remoteSel, file.path) },
                onSwipe = { index -> swipeSelect(false, index) },
                onUp = {
                    parentOf(remotePath)?.let { up -> scope.launch { loadRemote(up) } }
                },
                onMenu = { file, index ->
                    focusRight = true
                    if (file.path !in remoteSel) {
                        remoteSel.clear()
                        remoteSel.add(file.path)
                    }
                    menuLeft = false
                    menuFile = file
                },
            )
        }
        // 底部工具条
        Column(Modifier.fillMaxWidth().background(colorScheme.surfaceContainer).navigationBarsPadding()) {
            Row(
                modifier = Modifier.fillMaxWidth().padding(horizontal = 4.dp, vertical = 2.dp),
                horizontalArrangement = Arrangement.SpaceEvenly,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                BottomAction("↑ 上级", enabled = !busy) {
                    val path = if (focusRight) remotePath else localPath
                    parentOf(path)?.let { up ->
                        scope.launch { if (focusRight) loadRemote(up) else loadLocal(up) }
                    }
                }
                BottomAction("新建", enabled = !busy) {
                    newName = "新建文件夹"
                    mkdirDialog = true
                }
                BottomAction("删除", enabled = !busy && (if (focusRight) remoteSel.isNotEmpty() else localSel.isNotEmpty())) {
                    deleteSelected()
                }
            }
        }
    }

    if (mkdirDialog) {
        Dialog(
            onDismissRequest = { mkdirDialog = false },
            properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
        ) {
            Box(Modifier.fillMaxSize().background(Color.Black.copy(alpha = 0.35f)).clickable { mkdirDialog = false }, contentAlignment = Alignment.Center) {
                Column(
                    Modifier.width(340.dp).clip(RoundedCornerShape(20.dp))
                        .background(colorScheme.surfaceContainer).clickable { }.padding(18.dp),
                ) {
                    Text("新建", fontSize = 18.sp, fontWeight = FontWeight.Bold)
                    Spacer(Modifier.height(10.dp))
                    BasicTextField(
                        value = newName,
                        onValueChange = { newName = it },
                        singleLine = true,
                        textStyle = TextStyle(fontSize = 14.sp, color = colorScheme.onSurface),
                        modifier = Modifier.fillMaxWidth()
                            .clip(RoundedCornerShape(10.dp))
                            .background(colorScheme.surface)
                            .padding(horizontal = 10.dp, vertical = 8.dp),
                    )
                    Spacer(Modifier.height(14.dp))
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        TextButton(text = "取消", onClick = { mkdirDialog = false }, modifier = Modifier.weight(1f))
                        TextButton(text = "文件", onClick = { createEntry(false) }, modifier = Modifier.weight(1f))
                        Button(
                            onClick = { createEntry(true) },
                            modifier = Modifier.weight(1f),
                            colors = ButtonDefaults.buttonColorsPrimary(),
                        ) {
                            Text("文件夹", color = HfxColors.current.onActionPrimary, fontSize = 13.sp, maxLines = 1, softWrap = false)
                        }
                    }
                }
            }
        }
    }

    // 传输期间的进度：每 50ms 读一次真值，和主页的接收进度条是同一套口径（同一份数据、同一份画法）。
    //
    // 数据源只有两个：
    //   1) server.trafficSnapshot()：每条通道累计发出/收到的字节 —— 画"各通道进度"几行、算速率；
    //   2) server.sendProgress / blockProgress（{@code BlockProgress}）：按块记的"哪条通道传了第几块"
    //      —— 画 IDM 式分段进度条：分段 = 相邻块归属变化处，每段填充 = 段内已完成块占比。
    //
    // 以前这里有两个错：
    //   · 分段来自 SendRanges 的"计划区间"，再拿"通道累计字节 ÷ 段份额"当填充 —— 通道累计字节是
    //     跨段的，一条通道抢了别人的段以后它的累计值早就超过新段的份额，那段一出现就整段填满，
    //     和主进度条（按累计字节算的 done）也对不上；接收方向则干脆按通道等分画假分段；
    //   · 每秒一次 onSpeedInfo + 用速率合成插值推 done，下一秒真值再盖回来（每秒回跳一格）。
    // 现在只喂真值，平滑全部交给面板（200ms tween / 分段 120ms）。
    // 一批被取消 / 中断收尾之后，队列里还有就接着发下一批（正常完成那条路在 runTransfer 里直接 drain）
    LaunchedEffect(drainTick) {
        if (drainTick > 0) drainPendingJobs()
    }

    LaunchedEffect(busy) {
        // 上一帧的累计字节（算速率）、已经显示过的累计字节（防回退）、低通后的速率
        val previous = HashMap<String, Long>()
        val shownBytes = HashMap<String, Long>()
        val smoothedSpeed = HashMap<String, Long>()
        var previousAt = android.os.SystemClock.elapsedRealtime()
        var lastDone = 0L
        // 「老口径算出来的 done 比总量还大」这条日志上一次打的时刻（限流，别每 50ms 刷一行）
        var rawOverflowLoggedAt = 0L
        while (busy) {
            kotlinx.coroutines.delay(50)
            // delay 期间传输可能已经收尾了，这时候不能再拿旧快照覆盖收尾补满的进度
            if (!busy) break
            // 电脑端点暂停/继续时，这里的暂停闸门会被会话线程改掉，弹窗跟着显示"已暂停"
            xferPopupPaused = server.isTransferPaused
            val now = android.os.SystemClock.elapsedRealtime()
            val dt = (now - previousAt).coerceAtLeast(1)
            previousAt = now
            // 只读字段，别在主线程上做 IO；重建期间 connections 可能被整体换掉，取不到就当这一帧空
            val snapshot = try {
                server.trafficSnapshot()
            } catch (e: Throwable) {
                emptyList()
            }
            // 分块真值：发送方向读 sendProgress（块写出去以后才记），接收方向读 blockProgress
            val blockProgress = try {
                (if (xferPopupSending) server.sendProgress else server.blockProgress).snapshot()
            } catch (e: Throwable) {
                null
            }
            var sum = 0L
            val channels = snapshot.map { channel ->
                val bytes = if (xferPopupSending) channel.uploaded else channel.downloaded
                sum += bytes
                val before = previous[channel.name]
                previous[channel.name] = bytes
                // 各通道行也按真值做差算速率，和主进度条同一个来源（以前这列恒为 0，只有每秒一次的字节数在动）
                val instant = if (before != null && bytes >= before) (bytes - before) * 1000L / dt else 0L
                // 100ms 采样太碎：一条通道常有"这一拍还没写完一块"的空拍，直接用瞬时值
                // 就会在"38 MB/s"和"正在发送数据…"之间闪。做 1 秒的一阶低通（和接收方向
                // 用 1 秒流量算通道速率的口径一致），空拍只是慢慢衰减，不会掉到 0。
                val lastSpeed = smoothedSpeed[channel.name] ?: 0L
                // 这条通道已经收尾了吗（EOF 发完了）：之后它不会再有字节流动
                val finished = xferPopupDoneNames.contains(channel.name)
                // 暂停/已收尾/等待电脑校验：这三段时间里没有字节在流动，速率必须归零。
                // 不停在归零会出两个问题：低通衰减残留一个 "8 B/s" 这种看着像出错的数字；
                // 更要紧的是行里的显示顺序是「速率>0 就显示速率，否则才显示已完成」——
                // 速率一直不归零，已经传完的通道就永远挂着最后一个 MB/s 数字，
                // 永远不显示"已完成"（用户报的"传输结束后各通道速率没有归零"）。
                val speed = if (xferPopupPaused || xferPopupWaiting || finished) 0L
                else (lastSpeed + (instant - lastSpeed) * dt / 1000L).coerceAtLeast(0L)
                smoothedSpeed[channel.name] = speed
                // 收尾时传输核心会把每通道累计值清零（resetTotalTrafficInfo），
                // 已经显示过的数字不能跟着抹掉，否则"各通道进度"在等待校验时会全变 0 B
                val held = maxOf(shownBytes[channel.name] ?: 0L, bytes)
                shownBytes[channel.name] = held
                ChannelStat(channel.name, held, speed, finished)
            }
            // 单文件才有"整条进度条 = 这一个文件的块空间"这回事，分段才画得出来。
            // 多文件/文件夹没有跨文件的块空间，退回整条连续进度（老代码按通道等分画的是假分段）。
            val singleFile = xferPopupSingleFile && blockProgress != null &&
                blockProgress.totalSize > 0 && blockProgress.doneBlocks > 0
            // done 的唯一真相源：这一批的「按块去重」字节账本（TransferLedger）。
            //
            // 以前多文件走的是"各通道原始线上字节相加"，那是错的，也是「4 GB / 2 GB」的根：
            //   · 同一个块被重投 / 在两条通道上各写一遍，原始字节记两次；
            //   · 取消 → 电脑端重建传输通道之后，connections 里还能用的旧通道是原对象，
            //     累计值里带着上一笔传输的字节，界面一累加就凭空多出几百 MB；
            //   · 单文件读 blockProgress（文件级）、多文件读通道字节（全局），两条路口径还不一样。
            // 现在两个分支都用同一本批次账本：跨文件累计、同一 (文件, 块号) 只算一次。
            val ledgerBytes = try {
                server.progressLedger.doneBytes()
            } catch (e: Throwable) {
                0L
            }
            // 续传基线照旧单独加：它记的是"对端/本机已经有"的块，那些块一个字节都没上网，
            // 账本里没有它们 —— 续传从 62% 起跳靠的就是这一项，语义不变。
            val cap = if (xferPopupTotal > 0) xferPopupTotal else Long.MAX_VALUE
            // 老口径（各通道原始字节相加），只留着做对照日志，不再参与显示
            val rawDone = xferPopupResumeBase + sum
            val done = minOf(xferPopupResumeBase + ledgerBytes, cap)
            if (xferPopupTotal > 0 && rawDone > xferPopupTotal && now - rawOverflowLoggedAt >= 2000L) {
                // 防御性日志：老口径超过总量时留一行证据（显示层现在已经夹紧，界面上看不出来了）
                rawOverflowLoggedAt = now
                top.weixiansen574.hybridfilexfer.core.HFXLog.d("进度 done>total：原始口径 " + rawDone
                    + "（续传基线 " + xferPopupResumeBase + " + 各通道合计 " + sum + "）> 总量 "
                    + xferPopupTotal + "；按块账本 " + ledgerBytes + "（" + server.progressLedger.fileCount()
                    + " 个文件）→ 夹紧后 " + done + "；通道 " + snapshot.joinToString(" ") {
                        it.name + "=" + (if (xferPopupSending) it.uploaded else it.downloaded)
                    })
            }
            // 数据发完要**两条**都成立：
            //   ① 按块真值追平总字节（done >= xferPopupTotal）；
            //   ② 发送方向还要每条通道都收到 EOF —— 慢通道上那块被快通道"救"过去重发以后，
            //      账本会先满（done = total），可慢通道的 socket 里那几 MB 还在往外挤（实测
            //      蓝牙那两条要挤一分多钟）。这时候就报「等待电脑校验…」的话，用户看到的是
            //      「没传完就进校验、分段条不动了、速度也没了，校验进度条还一直是 0」。
            // 接收方向没有 EOF 回调，只看 ①（收到的块才算 done，本来就不会提前）。
            val allChannelsFinished = xferPopupDoneNames.containsAll(snapshot.map { it.name })
            val dataFinished = xferPopupTotal > 0 && done >= xferPopupTotal &&
                (!xferPopupSending || allChannelsFinished)
            if (!xferPopupWaiting && dataFinished) {
                xferPopupWaiting = true
            }
            // 校验阶段：数据已经发完，两端在复算整文件 SHA-256。
            // 这时候把进度条清零，改用校验的字节数 —— 传输进度和校验进度共用同一条进度条，
            // 用户看到的是一条连续的线，而不是"传输满了之后干等几分钟"。
            // 数据阶段结束的判定两个方向不一样：发送方向看"每条通道的 EOF 都发出去了"，
            // 接收方向没有这个回调，就看按块真值是不是已经满 —— 两边都要能进校验阶段，
            // 否则接收方向校验时（手机自己在算 SHA-256，最该有进度的那一边）进度条是死的。
            val dataPhaseDone = xferPopupWaiting || dataFinished
            val verifyTotal = if (dataPhaseDone) {
                top.weixiansen574.hybridfilexfer.core.HFXService.verifyTotalBytes()
            } else 0L
            val verifyDone = if (dataPhaseDone) {
                top.weixiansen574.hybridfilexfer.core.HFXService.verifyDoneBytes()
            } else 0L
            val verifying = verifyTotal > 0 && verifyDone < verifyTotal
            val shown = when {
                // 校验在跑：条子上只有校验这一段的百分比
                verifying -> verifyDone
                // 数据发完、正在等电脑端算完：钉在 total 上，别被不再增长的真值拉回去
                xferPopupWaiting && xferPopupTotal > 0 -> xferPopupTotal
                // 真值偶发回退（重建换掉 connections、每块计数器重新开始）时不回跳，等它追上来；
                // 但"不回跳"不能变成"超量的旧值赖在上面"：和 done 一样一律夹到总量，
                // 否则一次超量（4 GB / 2 GB）会永久停在那个数上（lastDone 是自己上一帧的显示值）。
                else -> minOf(maxOf(done, lastDone), cap)
            }
            lastDone = shown
            val shownTotal = if (verifying) verifyTotal else xferPopupTotal
            val verifyPercent = if (verifying) (verifyDone * 100 / verifyTotal).toInt() else -1
            val complete = !verifying && (xferPopupWaiting || (xferPopupTotal > 0 && shown >= xferPopupTotal))
            val segments = if (singleFile && !verifying) {
                blockProgress!!.segments.map { seg ->
                    SegInfo(
                        owner = seg.owner,
                        // start/end 是块索引，分段条只拿它当"宽度权重"，同一份快照里口径一致
                        start = seg.start,
                        end = seg.end,
                        filled = if (complete) 1f else seg.filled,
                    )
                }
            } else {
                emptyList()
            }
            xferPopupDone = shown
            xferPopupTotalShown = shownTotal
            xferPopupVerifyPercent = verifyPercent
            xferPopupChannels = channels
            xferPopupSegments = segments
            // 应用外悬浮窗：只有切出去（appVisible=false）时才显示，跟着这份快照走
            // （分段也一起给它，悬浮窗和应用内弹窗必须是同一个样子）
            GlobalTransferOverlay.reportSend(
                UiState(
                    xferActive = true,
                    xferName = xferPopupName,
                    xferDone = shown,
                    xferTotal = shownTotal,
                    xferBytes = shown,
                    xferChannels = channels,
                    xferSegments = segments,
                    xferNote = when {
                        verifyPercent >= 0 -> "校验中 " + verifyPercent + "%"
                        xferPopupWaiting -> "等待电脑校验…"
                        else -> ""
                    },
                    xferCount = 1,
                    xferLabel = server.displayName,
                    xferId = -1,
                ),
                sending = xferPopupSending,
            )
        }
        // 收尾再投一帧：把各通道速率清零。busy 变 false 以后轮询就停了，
        // 不补这一帧的话弹窗/悬浮窗会一直停在最后那个"某某 MB/s"上（用户报的第二个问题）。
        // 字节数保留（等待校验时要看得见每条通道传了多少），只清速率。
        val tail = xferPopupChannels.map { it.copy(speed = 0) }
        if (tail.isNotEmpty()) {
            xferPopupChannels = tail
            GlobalTransferOverlay.reportSend(
                UiState(
                    xferActive = false,
                    xferName = xferPopupName,
                    xferDone = xferPopupDone,
                    xferTotal = xferPopupTotal,
                    xferBytes = xferPopupDone,
                    xferChannels = tail,
                    xferSegments = xferPopupSegments,
                    xferCount = 1,
                    xferLabel = server.displayName,
                    xferId = -1,
                ),
                sending = xferPopupSending,
            )
        }
    }

    if (xferPopup) {
        // 「任务队列」：正在传的这一批排第 1，后面排队的依次往下 —— 窗口打开的是第一个任务，
        // 队列信息挂在窗口下半部分（用户 2026-11-15 要的就是这个：第二个文件排队时要看得见）。
        // 没有排队的批（最常见的情况）就传空列表，面板和以前一个像素都不差。
        // 读 queueVersion：pendingJobs 不是 Compose 状态，靠它触发重组。
        val pendingSnapshot = remember(queueVersion) { pendingJobs.toList() }
        val queueRows = ArrayList<QueueRow>()
        if (pendingSnapshot.isNotEmpty()) {
            queueRows.add(
                QueueRow(
                    0,
                    1,
                    // 用这一批自己的文件列表，别用 xferPopupName（那是「当前正上传的那个文件」，
                    // 多文件/文件夹时会变成路径）
                    currentJob?.let { queueTitle(it.files) } ?: "正在发送的一批",
                    formatSizeText(xferPopupDone) + " / " + formatSizeText(xferPopupTotal) + " · " +
                        server.displayName,
                    when {
                        xferPopupPaused -> "已暂停"
                        xferPopupVerifyPercent >= 0 -> "校验中 " + xferPopupVerifyPercent + "%"
                        xferPopupWaiting -> "等待电脑校验"
                        else -> "正在发送"
                    },
                    true,
                    false,
                    false,
                ),
            )
            pendingSnapshot.forEachIndexed { index, job ->
                queueRows.add(
                    QueueRow(
                        index + 2,
                        index + 2,
                        queueTitle(job.files),
                        formatSizeText(job.files.sumOf { if (it.size > 0) it.size else 0L }) + " · 等待中",
                        "前面还有 " + (index + 1) + " 个",
                        false,
                        true,
                        true,
                    ),
                )
            }
        }
        // 分段进度条的数据由上面 50ms 的轮询算好（xferPopupSegments）：一条通道一段，
        // 段宽 = 这一段占多少块，填充 = 段内已完成块占比。和主页接收进度条同一个来源、同一套画法。
        ReceiveProgressPanel(
            state = UiState(
                xferActive = true,
                xferName = xferPopupName,
                xferDone = xferPopupDone,
                xferTotal = if (xferPopupTotalShown > 0) xferPopupTotalShown else xferPopupTotal,
                xferBytes = xferPopupDone,
                xferSegments = xferPopupSegments,
                xferChannels = xferPopupChannels,
                xferPaused = xferPopupPaused,
                // 校验阶段直接报百分比（进度条同时也在走）；只剩等电脑端复算时才是"等待电脑校验…"
                xferNote = when {
                    xferPopupVerifyPercent >= 0 -> "校验中 " + xferPopupVerifyPercent + "%"
                    xferPopupWaiting -> "等待电脑校验…"
                    else -> ""
                },
                xferCount = 1,
                xferLabel = server.displayName,
                xferId = -1,
            ),
            onDismiss = {
                xferPopup = false
                // 只收起进度弹窗，传输继续；记住用户已关闭，退后台后不得由全局悬浮窗重新弹出。
                top.weixiansen574.hybridfilexfer.ProgressWindowPolicy.dismissCurrentTransfer()
            },
            sending = xferPopupSending,
            // 排队的这几批画在面板下半部分；点行上的「取消」把它从队列里拿掉
            queue = queueRows,
            onQueueCancel = { id ->
                val at = id - 2
                if (at >= 0 && at < pendingSnapshot.size) {
                    pendingJobs.remove(pendingSnapshot[at])
                    queueVersion++
                    toast("已取消排队")
                }
            },
            onPause = {
                xferPopupPaused = true
                server.pauseTransfer()
            },
            onResume = {
                xferPopupPaused = false
                server.resumeTransfer()
            },
            // 取消不再"一按就断"：先问一句已经传过去的那部分要不要保留
            onCancel = { askCancelTransfer() },
        )
    }

    // 「取消传输」确认框自己和面板一样是个 Dialog 窗口，所以放在 if (xferPopup) 外面 ——
    // 用户选了之后 xferPopup 会立刻收起，确认框要能跟着一起消失
    if (cancelConfirm) {
        CancelTransferDialog(
            // sending=true：半截文件在电脑上（发送方向）；false：在本机（接收方向）
            sending = xferPopupSending,
            onKeep = { cancelTransferNow(true) },
            onDiscard = { cancelTransferNow(false) },
            onDismiss = { cancelConfirm = false },
        )
    }

    if (menuFile != null) {
        val file = menuFile!!
        val left = menuLeft
        val count = if (left) localSel.size else remoteSel.size
        Dialog(
            onDismissRequest = { menuFile = null },
            properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
        ) {
            Box(
                Modifier.fillMaxSize().background(Color.Black.copy(alpha = 0.35f)).clickable { menuFile = null },
                contentAlignment = Alignment.Center,
            ) {
                Column(
                    Modifier.width(322.dp).clip(RoundedCornerShape(22.dp))
                        .background(colorScheme.surfaceContainer).clickable { }.padding(16.dp),
                ) {
                    Text("已选 " + count + " 项", fontSize = 16.sp, fontWeight = FontWeight.Bold)
                    Spacer(Modifier.height(2.dp))
                    Text(
                        if (left) "手机窗口" else "电脑窗口",
                        fontSize = 11.sp,
                        color = colorScheme.onSurfaceVariantSummary,
                    )
                    Spacer(Modifier.height(12.dp))
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                        MenuTile(if (left) "复制 →" else "← 复制", Modifier.weight(1f)) {
                            menuFile = null
                            startTransfer(false, left)
                        }
                        MenuTile(if (left) "移动 →" else "← 移动", Modifier.weight(1f)) {
                            menuFile = null
                            startTransfer(true, left)
                        }
                    }
                    Spacer(Modifier.height(10.dp))
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                        MenuTile("删除", Modifier.weight(1f)) {
                            menuFile = null
                            deleteSelected()
                        }
                        MenuTile("重命名", Modifier.weight(1f)) {
                            renameFile = file
                            renameName = file.name
                            menuFile = null
                        }
                    }
                    Spacer(Modifier.height(10.dp))
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                        MenuTile("属性", Modifier.weight(1f)) {
                            propsFile = file
                            menuFile = null
                        }
                        Spacer(Modifier.weight(1f))
                    }
                    Spacer(Modifier.height(14.dp))
                    TextButton(text = "取消", onClick = { menuFile = null }, modifier = Modifier.fillMaxWidth())
                }
            }
        }
    }

    if (renameFile != null) {
        Dialog(
            onDismissRequest = { renameFile = null },
            properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
        ) {
            Box(
                Modifier.fillMaxSize().background(Color.Black.copy(alpha = 0.35f)).clickable { renameFile = null },
                contentAlignment = Alignment.Center,
            ) {
                Column(
                    Modifier.width(300.dp).clip(RoundedCornerShape(20.dp))
                        .background(colorScheme.surfaceContainer).clickable { }.padding(18.dp),
                ) {
                    Text("重命名", fontSize = 18.sp, fontWeight = FontWeight.Bold)
                    Spacer(Modifier.height(10.dp))
                    BasicTextField(
                        value = renameName,
                        onValueChange = { renameName = it },
                        singleLine = true,
                        textStyle = TextStyle(fontSize = 14.sp, color = colorScheme.onSurface),
                        modifier = Modifier.fillMaxWidth()
                            .clip(RoundedCornerShape(10.dp))
                            .background(colorScheme.surface)
                            .padding(horizontal = 10.dp, vertical = 8.dp),
                    )
                    Spacer(Modifier.height(14.dp))
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        TextButton(text = "取消", onClick = { renameFile = null }, modifier = Modifier.weight(1f))
                        Button(
                            onClick = {
                                val file = renameFile
                                if (file != null) {
                                    renameEntry(file, renameName, menuLeft)
                                }
                            },
                            modifier = Modifier.weight(1f),
                            colors = ButtonDefaults.buttonColorsPrimary(),
                        ) { Text("确定", color = HfxColors.current.onActionPrimary) }
                    }
                }
            }
        }
    }

    if (propsFile != null) {
        val file = propsFile!!
        Dialog(
            onDismissRequest = { propsFile = null },
            properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
        ) {
            Box(
                Modifier.fillMaxSize().background(Color.Black.copy(alpha = 0.35f)).clickable { propsFile = null },
                contentAlignment = Alignment.Center,
            ) {
                Column(
                    Modifier.width(320.dp).clip(RoundedCornerShape(20.dp))
                        .background(colorScheme.surfaceContainer).clickable { }.padding(18.dp),
                ) {
                    Text("属性", fontSize = 18.sp, fontWeight = FontWeight.Bold)
                    Spacer(Modifier.height(8.dp))
                    Text("名称：" + file.name, fontSize = 12.sp)
                    Text("路径：" + file.path, fontSize = 12.sp)
                    Text("大小：" + if (file.isDirectory) "文件夹" else formatSizeText(file.size), fontSize = 12.sp)
                    Text("修改时间：" + timeText(file.lastModified()), fontSize = 12.sp)
                    Spacer(Modifier.height(14.dp))
                    Button(
                        onClick = { propsFile = null },
                        modifier = Modifier.fillMaxWidth(),
                        colors = ButtonDefaults.buttonColorsPrimary(),
                    ) { Text("知道了", color = HfxColors.current.onActionPrimary) }
                }
            }
        }
    }

    if (message.isNotEmpty()) {
        Box(
            Modifier.fillMaxSize().background(Color.Black.copy(alpha = 0.35f)).clickable { message = "" },
            contentAlignment = Alignment.Center,
        ) {
            Column(
                Modifier.width(280.dp).clip(RoundedCornerShape(20.dp))
                    .background(colorScheme.surfaceContainer).clickable { }.padding(18.dp),
            ) {
                Text("提示", fontSize = 17.sp, fontWeight = FontWeight.Bold)
                Spacer(Modifier.height(8.dp))
                Text(message, fontSize = 13.sp)
                Spacer(Modifier.height(14.dp))
                Button(
                    onClick = { message = "" },
                    modifier = Modifier.fillMaxWidth(),
                    colors = ButtonDefaults.buttonColorsPrimary(),
                ) { Text("知道了", color = HfxColors.current.onActionPrimary) }
            }
        }
    }
}

@Composable
private fun MenuTile(label: String, modifier: Modifier = Modifier, onClick: () -> Unit) {
    val colorScheme = HfxColors.current
    Box(
        modifier = modifier
            .height(46.dp)
            .clip(RoundedCornerShape(12.dp))
            .background(colorScheme.surface)
            .clickable { onClick() },
        contentAlignment = Alignment.Center,
    ) {
        Text(label, fontSize = 14.sp, color = colorScheme.onSurface)
    }
}

@Composable
private fun BottomAction(label: String, enabled: Boolean, onClick: () -> Unit) {
    TextButton(text = label, onClick = onClick, enabled = enabled)
}

@OptIn(androidx.compose.foundation.ExperimentalFoundationApi::class)
@Composable
private fun FilePane(
    title: String,
    path: String,
    files: List<RemoteFile>,
    selected: MutableList<String>,
    loading: Boolean,
    focused: Boolean,
    modifier: Modifier,
    onFocus: () -> Unit,
    onOpen: (String) -> Unit,
    onToggle: (RemoteFile) -> Unit,
    onSwipe: (Int) -> Unit,
    onUp: () -> Unit,
    onMenu: (RemoteFile, Int) -> Unit,
) {
    val colorScheme = HfxColors.current
    val folders = files.count { it.isDirectory }
    val fileCount = files.size - folders
    // 焦点：在这个窗格里**碰到或滑动**就切过来（不必先选中文件）。
    // 以前只有点行/点标题才会 onFocus()，用户想对另一边按「新建」「删除」时
    // 得先随便点个文件，很反直觉。这里在 Initial 阶段看按下事件、不消费，
    // 所以滚动、横滑选择、长按都能顺带切换焦点。
    val paneFocus = Modifier.pointerInput(Unit) {
        awaitPointerEventScope {
            while (true) {
                val event = awaitPointerEvent(androidx.compose.ui.input.pointer.PointerEventPass.Initial)
                if (event.changes.any { it.pressed }) {
                    onFocus()
                }
            }
        }
    }
    Column(
        modifier.fillMaxHeight().then(paneFocus).background(
            if (focused) colorScheme.primary.copy(alpha = 0.04f) else Color.Transparent,
        ),
    ) {
        Column(
            Modifier.fillMaxWidth().clickable { onFocus() }.padding(horizontal = 8.dp, vertical = 5.dp),
        ) {
            Text(title, fontSize = 12.sp, fontWeight = FontWeight.Bold, color = if (focused) colorScheme.primary else colorScheme.onSurface)
            Spacer(Modifier.height(2.dp))
            Text(
                path,
                fontSize = 10.sp,
                color = colorScheme.onSurfaceVariantSummary,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                "文件夹 " + folders + " · 文件 " + fileCount + (if (path.startsWith("/")) "\n" + storageText(path) else ""),
                fontSize = 9.sp,
                color = colorScheme.onSurfaceVariantSummary,
                maxLines = 2,
            )
        }
        if (loading) {
            Text("读取中…", fontSize = 11.sp, modifier = Modifier.padding(8.dp))
        }
        val density = androidx.compose.ui.platform.LocalDensity.current
        // 行高：一次滑动跨过几行，用来算这一块选到哪
        var rowHeight by remember { mutableStateOf(0f) }
        LazyColumn(Modifier.weight(1f).fillMaxWidth()) {
            // 顶部「..」：返回上一级（和 MT 一样）
            if (parentOf(path) != null) {
                item(key = "..parent") {
                    Row(
                        modifier = Modifier.fillMaxWidth()
                            .clickable {
                                onFocus()
                                onUp()
                            }
                            .padding(horizontal = 6.dp, vertical = 5.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.Folder,
                            contentDescription = null,
                            tint = colorScheme.primary,
                            modifier = Modifier.size(16.dp),
                        )
                        Spacer(Modifier.width(5.dp))
                        Text("..", fontSize = 11.5.sp, fontWeight = FontWeight.Bold)
                    }
                }
            }
            itemsIndexed(files, key = { _, f -> f.path }) { index, file ->
                val checked = file.path in selected
                var dragOffset by remember(file.path) { mutableStateOf(0f) }
                val animatedOffset by animateFloatAsState(
                    targetValue = dragOffset,
                    animationSpec = spring(stiffness = 700f),
                    label = "rowSwipe",
                )
                val maxOffset = with(density) { 42.dp.toPx() }
                val haptic = LocalHapticFeedback.current
                Row(
                    modifier = Modifier.fillMaxWidth()
                        .offset { IntOffset(animatedOffset.roundToInt(), 0) }
                        .onSizeChanged { if (rowHeight <= 0f) rowHeight = it.height.toFloat() }
                        .background(if (checked) colorScheme.primary.copy(alpha = 0.14f) else Color.Transparent)
                        .pointerInput(files, file.path) {
                            var total = 0f
                            var startY = 0f
                            var lastY = 0f
                            detectHorizontalDragGestures(
                                onDragStart = { offset ->
                                    startY = offset.y
                                    lastY = offset.y
                                },
                                onHorizontalDrag = { change, dragAmount ->
                                    total += dragAmount
                                    lastY = change.position.y
                                    dragOffset = total.coerceIn(-maxOffset, maxOffset)
                                },
                                onDragEnd = {
                                    val threshold = with(density) { 30.dp.toPx() }
                                    if (kotlin.math.abs(total) > threshold) {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        onSwipe(index)
                                    }
                                    dragOffset = 0f
                                },
                                onDragCancel = { dragOffset = 0f },
                            )
                        }
                        .combinedClickable(
                            onClick = {
                                onFocus()
                                // 多选状态（已有选中项）：点谁都是勾选/取消；空闲时点文件夹进入、点文件开始多选
                                if (selected.isNotEmpty()) {
                                    onToggle(file)
                                } else if (file.isDirectory) {
                                    onOpen(file.path)
                                } else {
                                    onToggle(file)
                                }
                            },
                            onLongClick = {
                                onFocus()
                                onMenu(file, index)
                            },
                        )
                        .padding(horizontal = 6.dp, vertical = 5.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Icon(
                        imageVector = if (file.isDirectory) Icons.Rounded.Folder else Icons.Rounded.InsertDriveFile,
                        contentDescription = null,
                        tint = colorScheme.primary,
                        modifier = Modifier.size(16.dp),
                    )
                    Spacer(Modifier.width(5.dp))
                    Column(Modifier.weight(1f)) {
                        Text(
                            file.name,
                            fontSize = 11.5.sp,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            color = colorScheme.onSurface,
                        )
                        Text(
                            if (file.isDirectory) timeText(file.lastModified())
                            else timeText(file.lastModified()) + "   " + formatSizeText(file.size),
                            fontSize = 9.sp,
                            color = colorScheme.onSurfaceVariantSummary,
                            maxLines = 1,
                        )
                    }
                    if (checked) {
                        Text("✓", fontSize = 12.sp, color = colorScheme.primary)
                    }
                }
            }
        }
    }
}

private fun createLocalFile(parent: String, name: String): Boolean {
    val file = java.io.File(parent, name)
    return try {
        file.createNewFile()
    } catch (e: Throwable) {
        false
    }
}

private fun createRemoteFile(server: HFXServer, parent: String, name: String): Boolean {
    val path = if (parent.endsWith("/") || parent.endsWith("\\")) parent + name else parent + "/" + name
    return try {
        server.sendFilesToRemote(
            emptyList(),
            Directory(parent, Directory.getCurrentFileSystem()),
            Directory(path, server.remoteFileSystem),
            object : TransferFileCallback {
                override fun onFileUploading(iName: String?, path: String?, targetSize: Long, totalSize: Long) {}
                override fun onFileDownloading(iName: String?, path: String?, targetSize: Long, totalSize: Long) {}
                override fun onSpeedInfo(trafficInfoList: List<TrafficInfo>?) {}
                override fun onChannelComplete(iName: String?, traffic: Long, time: Long) {}
                override fun onChannelError(iName: String?, errorType: Int, message: String?) {}
                override fun onReadFileError(message: String?) {}
                override fun onWriteFileError(message: String?) {}
                override fun onComplete(isUpload: Boolean, traffic: Long, time: Long) {}
                override fun onIncomplete() {}
            },
        )
        true
    } catch (e: Throwable) {
        false
    }
}

private fun shortName(path: String?): String {
    if (path.isNullOrEmpty()) return ""
    val cut = maxOf(path.lastIndexOf('/'), path.lastIndexOf('\\'))
    return if (cut >= 0) path.substring(cut + 1) else path
}

private fun toggle(list: MutableList<String>, path: String) {
    if (path in list) list.remove(path) else list.add(path)
}

/** 比较路径用：去掉末尾的分隔符（"D:\" 这类根目录本身会被压成 "D:"） */
private fun normalizePath(path: String): String {
    val trimmed = path.trimEnd('/', '\\')
    return if (trimmed.isEmpty()) "/" else trimmed
}

private fun parentOf(path: String): String? {
    val trimmed = path.trimEnd('/', '\\')
    val idx = maxOf(trimmed.lastIndexOf('/'), trimmed.lastIndexOf('\\'))
    return when {
        idx > 0 -> trimmed.substring(0, idx)
        idx == 0 -> trimmed.substring(0, 1)
        else -> null
    }
}

private fun timeText(millis: Long): String {
    if (millis <= 0) return ""
    val format = java.text.SimpleDateFormat("yy-MM-dd HH:mm", java.util.Locale.US)
    return format.format(java.util.Date(millis))
}

private fun storageText(path: String): String {
    return try {
        val stat = StatFs(path)
        "储存：" + formatSizeText(stat.availableBytes) + "/" + formatSizeText(stat.totalBytes)
    } catch (e: Throwable) {
        ""
    }
}

/** 队列里一行的标题：单个文件用文件名，多个就「N 个文件」 */
private fun queueTitle(files: List<RemoteFile>): String =
    if (files.size == 1) files[0].name else files.size.toString() + " 个文件"

private fun formatSizeText(bytes: Long): String {
    if (bytes <= 0) return "0 B"
    val kb = 1024.0
    val b = bytes.toDouble()
    return when {
        b >= kb * kb * kb -> String.format(java.util.Locale.US, "%.2f GB", b / (kb * kb * kb))
        b >= kb * kb -> String.format(java.util.Locale.US, "%.1f MB", b / (kb * kb))
        b >= kb -> String.format(java.util.Locale.US, "%.0f KB", b / kb)
        else -> bytes.toString() + " B"
    }
}

private fun formatSpeedText(bytesPerSec: Long): String {
    return formatSizeText(bytesPerSec) + "/s"
}

