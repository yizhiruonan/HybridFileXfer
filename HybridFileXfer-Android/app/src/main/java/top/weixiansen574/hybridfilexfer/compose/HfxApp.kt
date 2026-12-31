package top.weixiansen574.hybridfilexfer.compose

import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.waitForUpOrCancellation
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Check
import androidx.compose.material.icons.rounded.Home
import androidx.compose.material.icons.rounded.PhonelinkRing
import androidx.compose.material.icons.rounded.Settings
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalContext
import androidx.core.content.ContextCompat
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import kotlin.math.roundToInt
import com.journeyapps.barcodescanner.ScanContract
import com.journeyapps.barcodescanner.ScanOptions
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import top.weixiansen574.hybridfilexfer.Config
import top.weixiansen574.hybridfilexfer.NetInterfaceInfo
import top.weixiansen574.hybridfilexfer.NetInterfaces
import top.weixiansen574.hybridfilexfer.R
import top.weixiansen574.hybridfilexfer.SendTasks
import top.weixiansen574.hybridfilexfer.ServerService
import top.weixiansen574.hybridfilexfer.ShareActivity
import top.weixiansen574.hybridfilexfer.compose.design.ArrowPreference
import top.weixiansen574.hybridfilexfer.compose.design.Button
import top.weixiansen574.hybridfilexfer.compose.design.ButtonDefaults
import top.weixiansen574.hybridfilexfer.compose.design.Card
import top.weixiansen574.hybridfilexfer.compose.design.HfxColors
import top.weixiansen574.hybridfilexfer.compose.design.HfxStyle
import top.weixiansen574.hybridfilexfer.compose.design.Icon
import top.weixiansen574.hybridfilexfer.compose.design.NavigationBar
import top.weixiansen574.hybridfilexfer.compose.design.NavigationBarItem
import top.weixiansen574.hybridfilexfer.compose.design.OverlayDropdownPreference
import top.weixiansen574.hybridfilexfer.compose.design.Scaffold
import top.weixiansen574.hybridfilexfer.compose.design.SliderPreference
import top.weixiansen574.hybridfilexfer.compose.design.SwitchPreference
import top.weixiansen574.hybridfilexfer.compose.design.Text
import top.weixiansen574.hybridfilexfer.compose.design.TextButton
import top.weixiansen574.hybridfilexfer.compose.design.TopAppBar
import top.weixiansen574.hybridfilexfer.core.pairing.QrAuthorizationStore
import java.net.InetAddress

private const val TAB_HOME = 0
private const val TAB_CONNECTIONS = 1
private const val TAB_SETTINGS = 2

/** 一条传输通道的进度（进度浮层表格里的一行） */
internal data class ChannelStat(
    val name: String,
    val bytes: Long,
    val speed: Long,
    val finished: Boolean,
)

/** 进度条上的一段：一个连接负责的文件区间（IDM 式动态分段） */
internal data class SegInfo(
    val owner: String,
    val start: Int,
    val end: Int,
    val filled: Float,
)

/** 一台已连接电脑的界面模型（B 方案：手机同时接多台电脑） */
internal data class PcConn(
    val id: Int,
    val label: String,
    val ip: String?,
    val channels: List<String>,
    val details: List<String>,
    val transferring: Boolean = false,
    val fileName: String = "",
    val done: Long = 0,
    val total: Long = 0,
    /** 当前文件的分段进度（一段 = 一条连接负责的区间，段数随动态切分变化） */
    val segments: List<SegInfo> = emptyList(),
    val channelStats: List<ChannelStat> = emptyList(),
    /** 当前传输是否被用户暂停 */
    val paused: Boolean = false,
)

internal data class UiState(
    val state: Int = 0,
    val connected: Boolean = false,
    val interfaceNames: List<String> = emptyList(),
    val connectedNames: List<String> = emptyList(),
    val connections: List<PcConn> = emptyList(),
    val channelCount: Int = 0,
    val maxConnections: Int = 3,
    // 电脑推送文件的实时进度
    val pushDir: String = "",
    val xferActive: Boolean = false,
    val xferName: String = "",
    val xferDone: Long = 0,
    val xferTotal: Long = 0,
    val xferCount: Int = 0,
    /** 所有连接累计接收的字节数（只增不减），用来算合计速率 */
    val xferBytes: Long = 0,
    /** 当前展示的那台电脑与它的分块进度 / 通道明细 */
    val xferId: Int = -1,
    val xferPaused: Boolean = false,
    val xferLabel: String = "",
    val xferSegments: List<SegInfo> = emptyList(),
    val xferChannels: List<ChannelStat> = emptyList(),
    /** 进度弹窗里的状态提示（例如"等待电脑校验…"），非空时顶替速率显示 */
    val xferNote: String = "",
    val mode: Int = 0,
    val autoConnect: Boolean = true,
    val localBuffer: Int = 256,
    val remoteBuffer: Int = 512,
    val homeDir: String = "",
    val absDir: String = "",
    val peerIp: String? = null,
    val subDir: String = "",
    val speedLimit: Int = 0,
    val disabledChannels: Set<String> = emptySet(),
    val updateRepo: String = "weixiansen574/HybridFileXfer",
    val lastPeak: Long = 0L,
    val wifiRate: String = "",
    val channelSpeeds: String = "",
    val usbSpeed: String = "",
    val rootState: String = "",
    val shellState: String = "",
    val version: String = "",
)

internal fun wifiRateText(context: Context): String {
    return try {
        val wifi = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as? android.net.wifi.WifiManager
        val info = wifi?.connectionInfo ?: return ""
        val speed = info.linkSpeed
        val frequency = info.frequency
        if (speed <= 0) return ""
        val band = when {
            frequency >= 5925 -> "6GHz"
            frequency >= 4900 -> "5GHz"
            frequency >= 2400 -> "2.4GHz"
            else -> ""
        }
        if (band.isEmpty()) speed.toString() + " Mbps" else speed.toString() + " Mbps（" + band + "）"
    } catch (e: Exception) {
        ""
    }
}

/** 把 SAF 的 tree URI 还原为真实路径（主存储 / SD 卡） */
internal fun treeUriToPath(uri: android.net.Uri): String? {
    return try {
        if (uri.authority != "com.android.externalstorage.documents") return null
        val docId = android.provider.DocumentsContract.getTreeDocumentId(uri) ?: return null
        val parts = docId.split(':', limit = 2)
        val volume = parts[0]
        val relative = if (parts.size > 1) parts[1] else ""
        val base = if (volume.equals("primary", ignoreCase = true)) {
            android.os.Environment.getExternalStorageDirectory().absolutePath
        } else {
            "/storage/" + volume
        }
        if (relative.isEmpty()) base else base + "/" + relative
    } catch (e: Exception) {
        null
    }
}

internal fun PcConn.connectionLabel(): String = pcConnectionLabel(ip, channels)

/** 把已连接电脑转换成界面模型（完整刷新和快速进度刷新共用） */
internal fun buildPcConnections(servers: List<top.weixiansen574.hybridfilexfer.droidcore.HFXServer>): List<PcConn> {
    return servers.map { server ->
        val live = ServerService.liveFor(server.id)
        PcConn(
            id = server.id,
            label = server.displayName,
            ip = server.peerIp,
            channels = server.connectionListINames,
            details = server.channelDetails,
            transferring = live.active,
            fileName = live.name,
            // 分段传输时"最后一块的位置"不能代表进度，按已完成块数算
            done = server.blockProgress.doneBytes,
            total = live.total,
            segments = server.blockProgress.segments().map { seg ->
                SegInfo(seg.owner ?: "", seg.start, seg.end, seg.filled)
            },
            channelStats = live.channelSnapshot().mapNotNull { stat ->
                stat.name?.let { name -> ChannelStat(name, stat.bytes, stat.speed, stat.finished) }
            },
            paused = server.isTransferPaused,
        )
    }
}

/**
 * 传输中的快速刷新：只读进度相关的轻量状态（端口/权限/版本都不重读），
 * 让进度条和速度每 100 多毫秒就能动一次，避免 800ms 一跳的顿挫感。
 */
internal fun readProgressState(base: UiState): UiState = try {
    val connections = buildPcConnections(ServerService.getConnections())
    val current = ServerService.currentTransfer()
    val currentConn = connections.firstOrNull { it.id == (current?.connectionId ?: -1) }
    return base.copy(
        state = ServerService.getState(),
        // 会话一建立就算已连接：握手过程中通道一条条接入，主页实时显示数量
        connected = connections.isNotEmpty() || ServerService.isConnected(),
        connections = connections,
        channelCount = connections.sumOf { it.channels.size },
        xferActive = current != null,
        xferName = current?.name ?: "",
        xferDone = currentConn?.done ?: 0,
        xferTotal = currentConn?.total ?: 0,
        xferId = currentConn?.id ?: -1,
        xferPaused = currentConn?.paused ?: false,
        xferCount = ServerService.transferringCount(),
        xferBytes = connections.filter { it.transferring }.sumOf { it.done },
        xferLabel = currentConn?.label ?: "",
        xferSegments = currentConn?.segments ?: emptyList(),
        xferChannels = currentConn?.channelStats ?: emptyList(),
    )
} catch (e: Throwable) {
    // 拔线那一下会话数据可能正被清空，读到半截就是空指针；
    // 进度读数出问题最多是数字闪一下，绝不能让异常冒到主线程把界面带走
    top.weixiansen574.hybridfilexfer.core.HFXLog.d("readProgressState 异常", e)
    base
}

/** 上次读到的好状态：拔线时读状态抛异常就退回它，界面不炸 */
private var lastGoodState: UiState? = null

internal fun readState(context: Context): UiState = try {
    val config = Config.getInstance(context)
    val servers = ServerService.getConnections()
    val connections = buildPcConnections(servers)
    val current = ServerService.currentTransfer()
    val currentConn = connections.firstOrNull { it.id == (current?.connectionId ?: -1) }
    return UiState(
        state = ServerService.getState(),
        // 会话一建立就算已连接：握手过程中通道一条条接入，主页实时显示数量
        connected = connections.isNotEmpty() || ServerService.isConnected(),
        interfaceNames = ServerService.getInterfaceNames(),
        connectedNames = ServerService.getConnectedInterfaceNames(),
        connections = connections,
        channelCount = connections.sumOf { it.channels.size },
        maxConnections = config.maxConnections,
        pushDir = config.pushDir,
        xferActive = current != null,
        xferName = current?.name ?: "",
        // 已完成字节按块数算（分段/乱序到达时，最后一块的位置不等于进度）
        xferDone = currentConn?.done ?: 0,
        xferTotal = currentConn?.total ?: 0,
        xferId = currentConn?.id ?: -1,
        xferPaused = currentConn?.paused ?: false,
        xferCount = ServerService.transferringCount(),
        // 合计速率用"各连接已完成字节"求和（按块统计，分段/乱序都不会乱跳），
        // 不能用 lastBlock 位置，旧算法在多通道时就地飙升
        xferBytes = connections.filter { it.transferring }.sumOf { it.done },
        xferLabel = currentConn?.label ?: "",
        xferSegments = currentConn?.segments ?: emptyList(),
        xferChannels = currentConn?.channelStats ?: emptyList(),
        mode = config.mode,
        autoConnect = config.isAutoConnectEnabled,
        localBuffer = config.localBufferCount,
        remoteBuffer = config.remoteBufferCount,
        homeDir = servers.firstOrNull()?.remoteHomeDir ?: "",
        absDir = config.remoteAbsDir,
        peerIp = servers.firstOrNull()?.peerIp,
        subDir = config.remoteSubDir,
        speedLimit = config.speedLimitMbps,
        disabledChannels = config.disabledChannels,
        updateRepo = config.updateRepo,
        lastPeak = config.lastPeakBytesPerSecond,
        wifiRate = wifiRateText(context),
        channelSpeeds = config.channelSpeeds,
        usbSpeed = UsbSpeed.query(context),
        rootState = PrivCheck.rootStatus(),
        shellState = PrivCheck.shizukuStatus(),
        version = versionName(context),
    ).also { lastGoodState = it }
} catch (e: Throwable) {
    // 传输中拔线、会话刚好被清掉时，读状态里任何一处空指针都会让整个界面闪退
    // （用户报的就是这个）。这里退回上一次读到的状态，下一轮轮询会自动恢复。
    top.weixiansen574.hybridfilexfer.core.HFXLog.d("readState 异常", e)
    lastGoodState ?: UiState()
}

@Composable
fun HfxApp(
    activity: ComponentActivity,
    themeMode: Int = 0,
    onThemeModeChange: (Int) -> Unit = {},
    uiStyle: Int = 0,
    onUiStyleChange: (Int) -> Unit = {},
    dynamicColor: Boolean = false,
    onDynamicColorChange: (Boolean) -> Unit = {},
) {
    var state by remember { mutableStateOf(readState(activity)) }
    var interfaces by remember { mutableStateOf(listOf<NetInterfaceInfo>()) }
    var uiScale by remember { mutableStateOf(Config.getInstance(activity).uiScale) }
    var numberDialog by remember { mutableStateOf<NumberDialogSpec?>(null) }
    var pcBrowse by remember { mutableStateOf(false) }
    // 取消接收后待决定"保留还是删除"的半成品文件
    var keepPartials by remember { mutableStateOf<List<String>>(emptyList()) }
    // 启动/停止服务期间先把按钮变灰，给用户"点击已收到"的反馈
    // 0 空闲 / 1 正在启动 / 2 正在停止（用两个方向，避免启动过程中按钮显示成"正在停止"）
    var serviceBusy by remember { mutableStateOf(0) }
    // 用户点了进度浮层外面把它关掉（传输继续，通知栏继续显示进度/速率）
    var xferPanelHidden by remember { mutableStateOf(false) }
    val pagerState = rememberPagerState(pageCount = { 3 })
    // 拖动滑块时临时禁用整页横滑，否则手势会被 HorizontalPager 抢走
    var sliderActive by remember { mutableStateOf(false) }
    val scope = rememberCoroutineScope()
    val haptic = LocalHapticFeedback.current

    // ---- 扫码连接电脑（3.9 / 3.9.2）----
    // 电脑出码、手机扫；扫到之后由**电脑**反向连手机的 5740（协议里手机始终是服务端）。
    // 扫到的内容 → 裁决 → 挂一次性授权 → 报到。两条入口（应用内扫码 / 外部 deep link）
    // 都走这里，免得两条路各写一套、日后改一处漏一处。
    //
    // 3.9.2 起两个入口**不再等价**：external=true 的那条一律拒绝（见 admitQrPayload 的注释）。
    // 这不是偷懒，是"凭据只能来自摄像头"那条边界 —— 外部链接是任何应用都能发的 intent。
    val handlePairPayload: (String, Boolean) -> Unit = { raw, external ->
        val admission = admitQrPayload(raw, external)
        val target = admission.target
        if (target == null) {
            Toast.makeText(activity, admission.message, Toast.LENGTH_LONG).show()
        } else {
            scope.launch {
                // 用实时会话而不是界面缓存；连接了其他电脑不算重复。
                val activePeerIps = top.weixiansen574.hybridfilexfer.droidcore.HFXServer
                    .snapshot().map { it.peerIp }
                if (target.isAlreadyConnected(activePeerIps)) {
                    Toast.makeText(activity, "已连接这台电脑，无需重复连接", Toast.LENGTH_SHORT).show()
                    return@launch
                }
                Toast.makeText(activity, "正在告诉电脑…", Toast.LENGTH_SHORT).show()
                val store = QrAuthorizationStore.get()
                val config = Config.getInstance(activity)
                val phonePort = config.serverPort
                // ---- 服务没在监听时先把它起来 ----
                //
                // 扫码这条路是"电脑反向连手机"，所以手机必须先有监听端口。没起来就直接报到的话，
                // 报到会**成功**（HTTP 打到了电脑），然后电脑连不回来 —— 用户看到"电脑收到了，
                // 正在连接…"却永远连不上，最有误导性的一种失败。
                //
                // 只影响这一次：不写"开机自启"之类的设置，也不改用户勾选的网卡列表（用
                // forAutoConnect 读的是已保存的选择）。起不来就明说该怎么做。
                if (!ServerService.isRunning()) {
                    Toast.makeText(activity, "正在启动服务…", Toast.LENGTH_SHORT).show()
                    val selected = NetInterfaces.forAutoConnect(activity)
                    if (selected.isEmpty()) {
                        Toast.makeText(
                            activity,
                            "这台手机没有可用的网卡，先回主页点「启动服务」再扫码",
                            Toast.LENGTH_LONG,
                        ).show()
                        return@launch
                    }
                    ServerService.startServer(
                        activity, config.mode, selected,
                        config.getLocalBufferCount(), config.getRemoteBufferCount(),
                    )
                    // 启动是异步的（绑端口要走一遍 IO），读到 STOPPED 就报错会误伤
                    withContext(Dispatchers.IO) {
                        val deadline = android.os.SystemClock.elapsedRealtime() + 5000
                        while (android.os.SystemClock.elapsedRealtime() < deadline &&
                            ServerService.getState() == ServerService.STATE_STOPPED
                        ) {
                            Thread.sleep(50)
                        }
                    }
                    if (ServerService.getState() == ServerService.STATE_STOPPED) {
                        Toast.makeText(
                            activity,
                            "服务没起来（可能端口被占用），先回主页点「启动服务」再扫码",
                            Toast.LENGTH_LONG,
                        ).show()
                        return@launch
                    }
                }
                // ---- 先挂授权，再报到 ----
                //
                // 顺序不能反：电脑收到 HTTP 200 之后会**立刻**反向连过来，两个动作之间只有
                // 几毫秒。等报到返回再挂，那条连接就有很大概率在授权还没挂上时到达 ——
                // 它会被判成"没有授权"，用户看到的是"扫了码没反应"。
                val grant = try {
                    withContext(Dispatchers.IO) { InetAddress.getByName(target.host) }.let { host ->
                        store.stage(target.secret, host, phonePort, System.currentTimeMillis())
                    }
                } catch (e: Exception) {
                    // 地址都解不出来：报到也一定失败，别在授权表里留东西
                    Toast.makeText(
                        activity,
                        "二维码里的电脑地址不对（" + target.host + "）",
                        Toast.LENGTH_LONG,
                    ).show()
                    return@launch
                }
                // 阻塞的 HTTP 调用，必须在 IO 线程
                val report = withContext(Dispatchers.IO) { reportToPc(target, phonePort) }
                if (!report.ok) {
                    // 只撤**自己那一枚**：期间用户可能已经重新扫了一枚新码，
                    // 无条件清表会把新的那枚一起撤掉（见 QrAuthorizationStore.revoke 的注释）
                    store.revoke(grant)
                }
                val text = if (report.ok) "电脑收到了，正在连接…" else "没连上：" + report.error
                Toast.makeText(activity, text, Toast.LENGTH_LONG).show()
            }
        }
    }
    val qrScan = rememberLauncherForActivityResult(ScanContract()) { result ->
        val contents = result.contents
        if (contents.isNullOrBlank()) return@rememberLauncherForActivityResult // 用户按了返回
        // 应用内扫码器：这是**唯一**接受扫码凭据的入口（摄像头 = 用户真的把镜头对准了屏幕）
        handlePairPayload(contents, false)
    }
    // 系统相机扫到 hfx://pair 会唤起本 App（见 AndroidManifest 的 hfx scheme）：
    // 那边由 Activity 塞进 QrIntents.pending，这里轮询取走 —— 平凡但可靠，
    // 不用为「界面已经画好了才来的 intent」再搭一套事件总线。
    LaunchedEffect(Unit) {
        while (true) {
            QrIntents.pending?.let { raw ->
                QrIntents.pending = null
                // external=true：这条路的输入来自任何应用都能发起的 ACTION_VIEW，
                // 与"用户把镜头对准屏幕"不是一回事 —— 裁决会拒绝它并提示用应用内扫码。
                handlePairPayload(raw, true)
            }
            delay(400)
        }
    }
    val launchQrScanner = {
        qrScan.launch(
            ScanOptions().apply {
                // 用 App 自己的扫码宿主（只多了"把底部提示挪出导航条"这一件事），
                // 不再直接用库里的 CaptureActivity —— 库的提示被系统导航条盖掉半行。
                setCaptureActivity(HfxScanActivity::class.java)
                setDesiredBarcodeFormats(ScanOptions.QR_CODE)
                setPrompt("对准电脑上的二维码")
                setBeepEnabled(false)
                // 锁住"进入那一刻"的方向：竖屏点进来扫就是竖屏，横屏点进来还是横屏。
                // 横竖由谁决定：AndroidManifest 里对 CaptureActivity 的覆盖（库自带那份写死
                // sensorLandscape，已覆盖成 unspecified）。这行只是把当前方向钉住，
                // 别改成 false —— 那会跟着传感器自由旋转（12-04 真机踩过：退出后设备留在横屏）。
                setOrientationLocked(true)
            },
        )
    }
    // 相机权限自己先问一遍，不交给扫码库去撞。
    // 实测（12-04）：直接让它去开相机会弹「抱歉，Android 相机出现问题。您可能需要重启设备」
    // —— 用户只是点了「拒绝」，却被告知设备要重启，这是错的提示。这里先查权限，
    // 没给就说清楚「没给相机权限」，而且不跳进扫码界面。
    val qrPermission = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        if (granted) {
            launchQrScanner()
        } else {
            Toast.makeText(activity, "没给相机权限就扫不了码；要去设置里打开才能用", Toast.LENGTH_LONG).show()
        }
    }
    val startQrScan = {
        if (ContextCompat.checkSelfPermission(activity, android.Manifest.permission.CAMERA)
            == PackageManager.PERMISSION_GRANTED
        ) {
            launchQrScanner()
        } else {
            qrPermission.launch(android.Manifest.permission.CAMERA)
        }
    }

    // 手动输入保存路径：SAF 不让选的目录（存储根、Android/data 等）用这个绕过去
    var pathDialog by remember { mutableStateOf(false) }

    // 「把通道开满」引导弹窗（BoostDialog）：两个入口共用一个弹窗实例 ——
    // 主页进来 1.2 秒自动弹一次（条件见 HomePage 的 LaunchedEffect），
    // 设置页的「榨干 IO」点了也弹它。放在这里而不是 HomePage 里，是因为
    // Pager 切到设置页时主页不再处于前台，弹窗挂在主页里会跟着一起"藏起来"。
    var boostVisible by remember { mutableStateOf(false) }
    // 这次是怎么打开的：设置里特意点进来（true）/ 主页自己冒出来（false）。
    // 只影响弹窗里那句提示的措辞：两个入口都要用户点「确定」才动系统开关
    // （判据在 BoostOpenGate 里，见 app/src/test 的 BoostOpenGateTest）
    var boostExplicit by remember { mutableStateOf(false) }

    // 选一个目录作为“电脑推送到手机”的保存位置
    val pickPushDir = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri != null) {
            val path = treeUriToPath(uri)
            if (path != null) {
                Config.getInstance(activity).pushDir = path
                state = readState(activity)
            }
        }
    }

    // 多台电脑时先把"发给谁"选清楚，再打开左右双窗口的传输页
    var transferTarget by remember { mutableStateOf(-1) }
    var targetChooser by remember { mutableStateOf(false) }
    var showTransfer by remember { mutableStateOf(false) }
    val pickFiles = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        if (!uris.isNullOrEmpty()) {
            val intent = Intent(activity, ShareActivity::class.java).apply {
                action = Intent.ACTION_SEND_MULTIPLE
                putParcelableArrayListExtra(Intent.EXTRA_STREAM, ArrayList(uris))
                type = "*/*"
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                putExtra(ShareActivity.EXTRA_CONNECTION_ID, transferTarget)
            }
            activity.startActivity(intent)
        }
    }

    fun beginTransfer() {
        val targets = state.connections
        if (targets.isEmpty()) return
        if (targets.size > 1) {
            targetChooser = true
        } else {
            transferTarget = targets.first().id
            showTransfer = true
        }
    }

    // 新的一次传输开始 → 重新显示浮层
    LaunchedEffect(state.xferActive) {
        if (state.xferActive) {
            xferPanelHidden = false
        }
    }
    // 应用内接收进度窗真正显示出来时，才解除“本轮不再自动弹窗”的抑制：
    // 用户在前台主动关掉应用内浮层后，退到后台不能又被无遮罩的系统悬浮窗顶上来；
    // 只有点通知重开、回到应用再次看到浮层或新传输开始才恢复显示。
    LaunchedEffect(state.xferActive, xferPanelHidden) {
        if (state.xferActive && !xferPanelHidden) {
            top.weixiansen574.hybridfilexfer.ProgressWindowPolicy.reopen()
        }
    }
    // 从通知栏点回应用（ON_RESUME）→ 浮层重新显示
    androidx.compose.runtime.DisposableEffect(activity) {
        val observer = androidx.lifecycle.LifecycleEventObserver { _, event ->
            if (event == androidx.lifecycle.Lifecycle.Event.ON_RESUME) {
                xferPanelHidden = false
            }
        }
        activity.lifecycle.addObserver(observer)
        onDispose { activity.lifecycle.removeObserver(observer) }
    }

    // 308：限速是两端共用的 —— 握手或电脑端改了这个值，服务那一侧会广播过来。
    // 收到就写进本进程的 Config 并刷新界面，免得「连接」页那一栏还显示旧数字
    // （界面和服务各有自己的 Config 单例，服务改了这边看不见）。
    androidx.compose.runtime.DisposableEffect(activity) {
        val ctx = activity.applicationContext
        val receiver = object : android.content.BroadcastReceiver() {
            override fun onReceive(context: Context, intent: Intent) {
                val mbps = intent.getIntExtra(ServerService.EXTRA_SPEED_LIMIT_SYNCED, -1)
                if (mbps < 0) return
                Config.getInstance(ctx).speedLimitMbps = mbps
                // readState 里有 root / 网卡等 shell 查询，别在主线程上做
                scope.launch {
                    state = withContext(Dispatchers.IO) { readState(ctx) }
                }
            }
        }
        // 只收本应用自己的广播（服务也是本应用，所以 NOT_EXPORTED 够用，也不怕外泄）
        androidx.core.content.ContextCompat.registerReceiver(
            ctx,
            receiver,
            android.content.IntentFilter(ServerService.ACTION_SPEED_LIMIT_SYNCED),
            androidx.core.content.ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        onDispose {
            try {
                ctx.unregisterReceiver(receiver)
            } catch (_: Exception) {
            }
        }
    }

    LaunchedEffect(Unit) {
        if (!hasStoragePermission(activity)) {
            try {
                activity.startActivity(
                    Intent(
                        android.provider.Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                        android.net.Uri.parse("package:" + activity.packageName),
                    ),
                )
            } catch (_: Exception) {
            }
        } else if (Config.getInstance(activity).isAutoConnectEnabled && !ServerService.isRunning()) {
            ServerService.startAuto(activity)
        }
        interfaces = try {
            val list = NetInterfaces.enumerate(activity)
            // 保存的勾选状态要应用上：不然「蓝牙共享网络默认不勾」这类规则在界面上看不出来
            NetInterfaces.applySaved(activity, list)
            list
        } catch (e: Exception) {
            emptyList()
        }
        var lastFullRead = 0L
        // 网卡集合变了但当时正在传文件：这一轮不能重开监听（会把传输掐断），
        // 记一个"欠着的重开"，等这一单结束后的下一圈再补（见下面 changed 那段）。
        var interfaceRefreshPending = false
        while (true) {
            // 用户点了常驻通知回到应用 → 重新弹出接收进度窗口
            if (ServerService.consumeShowTransfer()) {
                xferPanelHidden = false
            }
            // 用户取消接收后，服务会把半成品路径放这里，弹窗问"保留还是删除"
            val cancelledPartials = ServerService.takeCancelledPartials()
            if (cancelledPartials.isNotEmpty()) {
                keepPartials = cancelledPartials
            }
            val now = android.os.SystemClock.elapsedRealtime()
            // 传输中只刷进度相关的轻量状态（每 50ms），完全不做全量刷新：
            // readState 里有 root / 网卡等 shell 查询，跑一次要几百毫秒，插在中间就是每秒一次的顿挫。
            // 传输结束后再补一次全量刷新。
            if (state.xferActive) {
                state = withContext(Dispatchers.IO) { readProgressState(state) }
                delay(50)
                continue
            }
            lastFullRead = now
            val next = withContext(Dispatchers.IO) { readState(activity) }
            if (next != state) {
                state = next
            }
            // 实时刷新网卡：插拔数据线 / 连上或断开 WiFi 后不必重启应用。
            // 按名字合并，保留用户已做的勾选与指定 IP；新出现的网卡沿用枚举默认值。
            val fresh = withContext(Dispatchers.IO) {
                try {
                    NetInterfaces.enumerate(activity)
                } catch (e: Exception) {
                    null
                }
            }
            if (fresh != null) {
                val previous = interfaces.associateBy { it.name }
                fresh.forEach { item ->
                    val old = previous[item.name]
                    if (old != null) {
                        item.enabled = old.enabled
                        item.bindAddress = old.bindAddress
                    } else {
                        // 新冒出来的网卡（比如刚连上的 bt-pan）按保存的规则定勾选状态，
                        // 否则会按「默认全开」显示，蓝牙就自动勾上了
                        NetInterfaces.applySaved(activity, listOf(item))
                    }
                }
                val changed = fresh.size != interfaces.size || fresh.indices.any { index ->
                    val a = fresh[index]
                    val b = interfaces[index]
                    a.name != b.name ||
                        a.address?.hostAddress != b.address?.hostAddress ||
                        a.enabled != b.enabled ||
                        a.bindAddress != b.bindAddress
                }
                if (changed) {
                    interfaces = fresh
                    // 网卡列表变了要让服务按**新列表**重开监听，否则上一轮的网卡会残留
                    // （WiFi 重连后名字从 wlan0 变 wlan1、或者某张网卡整个消失，旧通道还在，
                    //  电脑端看着「6 条通道」实际只有一两条能用 —— 用户必须 force-stop 才好）。
                    //
                    // 注意不能再用 restartSession：它只带 EXTRA_FRESH、**不带网卡列表**，
                    // onStartCommand 在 requested 为空时什么都不做，通道集合根本不会重算。
                    // 真正的重算只有 startServer(带列表) 那一跳；用户勾选变化（toggleInterface）
                    // 用的也是它。服务端自己还有一套 ConnectivityManager 回调兜底，
                    // 这里这圈轮询是它不可用时的备份，两条路都指向同一个 startServer。
                    //
                    // 但**传输中绝不能这么干**：startServer 最终会走到 begin() → stopLoop(true)
                    // → disconnectAll()，正在跑的这一单当场被掐断。而这段代码在看的是
                    // 「手机 → 电脑」的分享发送（SendTasks），那条路上 xferActive 一直是 false
                    // （它来自 currentTransfer()/LIVE，只有「电脑 → 手机」推送才会置位），
                    // 所以上面那个 if (state.xferActive) 的保护在这里根本不起作用。
                    //
                    // 服务端自己的 ConnectivityManager 回调有 isBusy() 保护，这条路漏了，
                    // 两条路的口径必须一致：忙的时候不重开，等这轮结束再补。
                    //
                    // 注意不能只是"跳过"：interfaces 已经更新成新列表了，下一圈的 changed
                    // 就是 false，这次重开会永远丢 —— 用户看到的还是「蓝牙通道要重开 App 才有」。
                    // 所以忙的时候留一个 pending，由下面那段在传输结束后补做。
                    interfaceRefreshPending = true
                }
                if (interfaceRefreshPending && ServerService.isRunning()
                    && !ServerService.isBusy() && !SendTasks.isBusy()
                ) {
                    interfaceRefreshPending = false
                    try {
                        val config = Config.getInstance(activity)
                        ServerService.startServer(
                            activity, config.mode, NetInterfaces.forAutoConnect(activity),
                            config.getLocalBufferCount(), config.getRemoteBufferCount(),
                        )
                    } catch (_: Exception) {
                    }
                }
            }
            delay(if (next.connected) 800 else 1500)
        }
    }

    fun toggleInterface(name: String, checked: Boolean) {
        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
        val updated = interfaces.map { source ->
            val copy = NetInterfaceInfo(source.name, source.address)
            copy.enabled = if (source.name == name) checked else source.enabled
            copy.bindAddress = source.bindAddress
            copy.state = source.state
            copy
        }
        interfaces = updated
        try {
            NetInterfaces.save(activity, updated)
        } catch (_: Exception) {
        }
        if (ServerService.isRunning()) {
            // 网卡勾选变了得按新网卡列表重新规划通道：restartSession 只是重开当前这一轮会话，
            // 新勾上的网卡（比如蓝牙共享网络）不会因此多出通道，用户会以为勾了没用。
            try {
                val config = Config.getInstance(activity)
                ServerService.startServer(activity, config.mode, NetInterfaces.forAutoConnect(activity),
                    config.getLocalBufferCount(), config.getRemoteBufferCount())
            } catch (e: Exception) {
                ServerService.restartSession(activity)
            }
        }
    }

    fun toggleChannel(channel: String, enabled: Boolean) {
        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
        val disabled = Config.getInstance(activity).disabledChannels.toMutableSet()
        if (enabled) disabled.remove(channel) else disabled.add(channel)
        Config.getInstance(activity).disabledChannels = disabled
        state = readState(activity)
        if (ServerService.isRunning()) {
            ServerService.restartSession(activity)
        }
    }

    /** 等服务真正进入目标状态（服务状态的更新是异步的，读得太早会读到旧值） */
    fun waitForService(expected: (Int) -> Boolean, timeoutMs: Long) {
        val deadline = android.os.SystemClock.elapsedRealtime() + timeoutMs
        while (android.os.SystemClock.elapsedRealtime() < deadline) {
            if (expected(ServerService.getState())) return
            try {
                Thread.sleep(50)
            } catch (_: InterruptedException) {
                return
            }
        }
    }

    fun startServer() {
        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
        try {
            val config = Config.getInstance(activity)
            val selected = NetInterfaces.selected(interfaces)
            if (selected.isEmpty()) return
            NetInterfaces.save(activity, interfaces)
            // 绑端口 + 重新读状态（里面有 root/网卡查询，都是阻塞的）放到 IO 线程，
            // 否则主线程被占住，按钮点下去要等一会儿才有反应
            serviceBusy = 1
            scope.launch {
                try {
                    val began = android.os.SystemClock.elapsedRealtime()
                    withContext(Dispatchers.IO) {
                        ServerService.startServer(activity, config.mode, selected,
                            config.localBufferCount, config.remoteBufferCount)
                        // 等服务起来再刷新，避免按钮短暂回到"启动服务并等待连接"
                        waitForService({ it != ServerService.STATE_STOPPED }, 3000)
                    }
                    state = withContext(Dispatchers.IO) { readState(activity) }
                    // 操作太快时也把"正在启动…"显示够久，用户才看得见
                    val left = 500L - (android.os.SystemClock.elapsedRealtime() - began)
                    if (left > 0) kotlinx.coroutines.delay(left)
                } finally {
                    serviceBusy = 0
                }
            }
        } catch (_: Exception) {
            serviceBusy = 0
        }
    }

    fun setAutoConnect(enabled: Boolean) {
        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
        Config.getInstance(activity).isAutoConnectEnabled = enabled
        scope.launch {
            withContext(Dispatchers.IO) {
                if (enabled) ServerService.startAuto(activity) else ServerService.stopServer(activity)
            }
            state = withContext(Dispatchers.IO) { readState(activity) }
        }
    }

    fun setMode(index: Int) {
        Config.getInstance(activity).mode = index
        state = readState(activity)
    }

    fun applyScale(value: Float) {
        uiScale = value.coerceIn(0.8f, 1.1f)
        Config.getInstance(activity).uiScale = uiScale
    }

    fun applySpeedLimit(value: Int) {
        Config.getInstance(activity).speedLimitMbps = value
        // 308：限速是两端共用的 —— 本机这一侧的 SpeedLimiter 也要设（客户端模式的传输
        // 就跑在这个进程里），但真正要同步给电脑的那一版必须交给服务那一侧：
        // SpeedLimiter 是静态字段、按进程隔离，这里设的值服务那边看不见。
        top.weixiansen574.hybridfilexfer.core.SpeedLimiter.applyLocalBytesPerSecond(
            top.weixiansen574.hybridfilexfer.core.SpeedLimiter.mbpsToBytesPerSecond(value),
        )
        ServerService.pushSpeedLimit(activity, value)
        state = readState(activity)
    }

    val baseDensity = LocalDensity.current
    CompositionLocalProvider(
        LocalDensity provides Density(baseDensity.density * uiScale, baseDensity.fontScale * uiScale),
    ) {
        Box(modifier = Modifier.fillMaxSize()) {
        Scaffold(
            topBar = { TopAppBar(title = listOf("多轨快传", "连接", "设置")[pagerState.currentPage.coerceIn(0, 2)]) },
            bottomBar = {
                NavigationBar {
                    listOf(
                        "主页" to Icons.Rounded.Home,
                        "连接" to Icons.Rounded.PhonelinkRing,
                        "设置" to Icons.Rounded.Settings,
                    ).forEachIndexed { index, (label, icon) ->
                        NavigationBarItem(
                            selected = pagerState.currentPage == index,
                            onClick = {
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                scope.launch { pagerState.animateScrollToPage(index, animationSpec = androidx.compose.animation.core.tween(220)) }
                            },
                            icon = icon,
                            label = label,
                        )
                    }
                }
            },
        ) { padding ->
            HorizontalPager(
                state = pagerState,
                modifier = Modifier.fillMaxSize().padding(padding),
                beyondViewportPageCount = 1,
                userScrollEnabled = !sliderActive,
            ) { page ->
                when (page) {
                    TAB_HOME -> HomePage(
                        state = state,
                        serviceBusy = serviceBusy,
                        // 空闲时按"预计通道数"显示，口径必须和 ServerService.startServer 里的一致：
                        // 只有 WiFi/以太网开 4 条，USB（含 USB 网络共享 rndis0）和蓝牙都只开 2 条。
                        // 之前这里写的是「非 USB_ADB 一律 4 条」，rndis0 只开 2 条，
                        // 于是主页一直显示「8 条通道（2 条不通）」——那 2 条根本不存在。
                        plannedChannels = interfaces
                            .filter { it.enabled }
                            // 同一个函数算，口径不会再和 ServerService 跑偏
                            // （设置里「每张网卡几条通道」改了两边一起变）
                            .sumOf { ServerService.channelsPerInterface(activity, it.name) },
                        onStart = ::startServer,
                        onStop = {
                            if (serviceBusy == 0) {
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                serviceBusy = 2
                                scope.launch {
                                    try {
                                        val began = android.os.SystemClock.elapsedRealtime()
                                        withContext(Dispatchers.IO) {
                                            ServerService.stopServer(activity)
                                            // 等服务真正停掉再刷新，否则按钮会先变回"停止服务"再变"启动"
                                            waitForService({ it == ServerService.STATE_STOPPED }, 3000)
                                        }
                                        state = withContext(Dispatchers.IO) { readState(activity) }
                                        val left = 500L - (android.os.SystemClock.elapsedRealtime() - began)
                                        if (left > 0) kotlinx.coroutines.delay(left)
                                    } finally {
                                        serviceBusy = 0
                                    }
                                }
                            }
                        },
                        onTransfer = ::beginTransfer,
                        onOpenConnections = { scope.launch { pagerState.animateScrollToPage(TAB_CONNECTIONS) } },
                        onOpenSettings = { scope.launch { pagerState.animateScrollToPage(TAB_SETTINGS) } },
                        onBoostPrompt = { boostExplicit = false; boostVisible = true },
                    )
                    TAB_CONNECTIONS -> ConnectionsPage(
                        state = state,
                        interfaces = interfaces,
                        onToggleInterface = ::toggleInterface,
                        onToggleChannel = ::toggleChannel,
                        onOpenNumber = { spec -> numberDialog = spec },
                        onSpeedLimit = ::applySpeedLimit,
                        onScanQr = startQrScan,
                    )
                    else -> SettingsPage(
                        activity = activity,
                        state = state,
                        uiScale = uiScale,
                        themeMode = themeMode,
                        onThemeModeChange = onThemeModeChange,
                        uiStyle = uiStyle,
                        onUiStyleChange = onUiStyleChange,
                        dynamicColor = dynamicColor,
                        onDynamicColorChange = onDynamicColorChange,
                        onScaleChange = ::applyScale,
                        onSliderActiveChange = { sliderActive = it },
                        onAutoConnect = ::setAutoConnect,
                        onModeChange = ::setMode,
                        onOpenNumber = { spec -> numberDialog = spec },
                        onOpenUrl = { url -> openUrl(activity, url) },
                        onBrowsePc = { pcBrowse = true },
                        onPickPushDir = { pickPushDir.launch(null) },
                        onTypePushDir = { pathDialog = true },
                        onMaxConnections = { value ->
                            Config.getInstance(activity).maxConnections = value
                            state = readState(activity)
                        },
                        onBoost = { boostExplicit = true; boostVisible = true },
                    )
                }
            }
        }
        if (pathDialog) {
            TextDialog(
                spec = TextDialogSpec(
                    title = "保存路径",
                    subtitle = "例如 /storage/emulated/0/Download/HybridFileXfer",
                    initial = state.pushDir,
                ) { value ->
                    Config.getInstance(activity).pushDir = value.trim()
                    state = readState(activity)
                },
                onDismiss = { pathDialog = false },
                onConfirm = { value ->
                    Config.getInstance(activity).pushDir = value.trim()
                    state = readState(activity)
                    pathDialog = false
                },
            )
        }
        // 「把通道开满」引导弹窗：主页那个自动弹出和设置里的「榨干 IO」共用这一个实例
        val boostCtx = LocalContext.current
        BoostDialog(
            visible = boostVisible,
            autoBoost = boostExplicit,
            onDismiss = { boostVisible = false },
            onDismissForever = {
                Config.getInstance(boostCtx).setBoostPromptDismissed(true)
                boostVisible = false
            },
        )
        if (showTransfer) {
            val transferServer = ServerService.getServer(transferTarget)
            if (transferServer != null) {
                TransferScreen(
                    server = transferServer,
                    startLocal = "/storage/emulated/0",
                    onClose = { showTransfer = false },
                )
            }
        }
        if (state.xferActive && !xferPanelHidden) {
            ReceiveProgressPanel(
                state,
                onDismiss = {
                    xferPanelHidden = true
                    // 只收起进度窗；本轮传输期间后台不得再把全局悬浮窗自动弹出来。
                    top.weixiansen574.hybridfilexfer.ProgressWindowPolicy.dismissCurrentTransfer()
                },
            )
        }
        if (keepPartials.isNotEmpty()) {
            KeepPartialDialog(
                paths = keepPartials,
                onKeep = { keepPartials = emptyList() },
                onDelete = {
                    keepPartials.forEach { path ->
                        runCatching { java.io.File(path).delete() }
                    }
                    keepPartials = emptyList()
                },
            )
        }
        if (targetChooser) {
            PcChooserDialog(
                connections = state.connections,
                onDismiss = { targetChooser = false },
                onSelected = { id ->
                    transferTarget = id
                    targetChooser = false
                    showTransfer = true
                },
            )
        }
        }
    }
    if (pcBrowse) {
        PcFolderDialog(
            initialPath = state.absDir.ifEmpty { state.homeDir },
            peerIp = state.peerIp,
            onDismiss = { pcBrowse = false },
            onSelected = { path ->
                Config.getInstance(activity).remoteAbsDir = path
                pcBrowse = false
                state = readState(activity)
            },
        )
    }
    numberDialog?.let { spec ->
        NumberDialog(spec = spec, onDismiss = { numberDialog = null }, onConfirm = { value ->
            spec.onConfirm(value)
            numberDialog = null
        })
    }
}

@Composable
private fun HomePage(
    state: UiState,
    serviceBusy: Int,
    plannedChannels: Int,
    onStart: () -> Unit,
    onStop: () -> Unit,
    onTransfer: () -> Unit,
    onOpenConnections: () -> Unit,
    onOpenSettings: () -> Unit,
    onBoostPrompt: () -> Unit,
) {
    LazyColumn(
        modifier = Modifier.fillMaxSize(),
        contentPadding = PaddingValues(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 96.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item {
            StatusCard(state, plannedChannels, onOpenConnections)
        }
        item {
            Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                SmallTile(
                    modifier = Modifier.weight(1f),
                    label = "通道",
                    value = if (state.connected) state.channelCount.toString() else plannedChannels.toString(),
                    onClick = onOpenConnections,
                )
                SmallTile(
                    modifier = Modifier.weight(1f),
                    label = "模式",
                    value = modeLabel(state.mode),
                    onClick = onOpenSettings,
                )
            }
        }
        item {
            when {
                serviceBusy == 1 -> Button(
                    onClick = {},
                    modifier = Modifier.fillMaxWidth(),
                    enabled = false,
                    colors = ButtonDefaults.buttonColorsPrimary(),
                ) {
                    Text("正在启动…", color = HfxColors.current.onActionPrimary)
                }
                serviceBusy == 2 -> Button(
                    onClick = {},
                    modifier = Modifier.fillMaxWidth(),
                    enabled = false,
                    colors = ButtonDefaults.buttonColorsPrimary(),
                ) {
                    Text("正在停止…", color = HfxColors.current.onActionPrimary)
                }
                state.state != ServerService.STATE_STOPPED -> Button(
                    onClick = onStop,
                    modifier = Modifier.fillMaxWidth(),
                    colors = ButtonDefaults.buttonColorsPrimary(),
                ) {
                    Text("停止服务", color = HfxColors.current.onActionPrimary)
                }
                else -> Button(
                    onClick = onStart,
                    modifier = Modifier.fillMaxWidth(),
                    colors = ButtonDefaults.buttonColorsPrimary(),
                ) {
                    Text("启动服务并等待连接", color = HfxColors.current.onActionPrimary)
                }
            }
        }
        item {
            TextButton(text = "传输文件", onClick = onTransfer, modifier = Modifier.fillMaxWidth(), enabled = state.connected)
        }
        if (state.homeDir.isNotEmpty()) {
            item {
                Text(
                    "接收文件夹：" + state.homeDir,
                    fontSize = 12.sp,
                    color = HfxColors.current.onSurfaceVariantSummary,
                    modifier = Modifier.padding(horizontal = 4.dp),
                )
            }
        }
    }
    // 「把通道开满」引导：进主页 1.2 秒后弹一次，点过「不再提示」或链路都开好了就不弹。
    // 延时是为了别和首帧的网卡枚举抢资源，也让用户先看到主页本身。
    val ctx = LocalContext.current
    LaunchedEffect(Unit) {
        delay(1200)
        val config = Config.getInstance(ctx)
        if (!config.isBoostPromptDismissed() && boostHasRoom(ctx)) {
            onBoostPrompt()
        }
    }
}

/**
 * 「连接」标签页：已连接的电脑 + 通道/网卡配置 + 环境信息。
 * （B 方案：一台手机同时接多台电脑；原来独立的「通道」页并到这里）
 */
@Composable
private fun ConnectionsPage(
    state: UiState,
    interfaces: List<NetInterfaceInfo>,
    onToggleInterface: (String, Boolean) -> Unit,
    onToggleChannel: (String, Boolean) -> Unit,
    onOpenNumber: (NumberDialogSpec) -> Unit,
    onSpeedLimit: (Int) -> Unit,
    onScanQr: () -> Unit,
) {
    val usb = interfaces.filter { it.name.startsWith("USB_ADB") }
    val wlan = interfaces.filter { !it.name.startsWith("USB_ADB") }
    // 每张网卡开几条通道要以设置为准，和 ServerService.startServer 用同一个函数
    val context = LocalContext.current
    LazyColumn(
        modifier = Modifier.fillMaxSize(),
        contentPadding = PaddingValues(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 96.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        item {
            ConnectedComputersCard(state)
        }
        // 扫码连接电脑：广播被掐的局域网（公司/学校常见的 AP 隔离、多 VLAN）靠它，
        // 家庭网也能省掉「在电脑上猜哪台手机」这一步。
        item {
            Card {
                ArrowPreference(
                    title = "扫码连接电脑",
                    summary = "电脑上点「扫码连接」出码，用这里扫它",
                    endActions = { ActionText("扫一扫") },
                    onClick = onScanQr,
                )
            }
        }
        item {
            Card {
                ArrowPreference(
                    title = "限速",
                    // 308 起这个值是两端共用的，电脑端改了这边也会跟着变
                    summary = "0 表示不限速；电脑端改了这里也会跟着变",
                    endActions = {
                        ActionText(if (state.speedLimit == 0) "不限速" else state.speedLimit.toString() + " MB/s")
                    },
                    onClick = {
                        onOpenNumber(
                            NumberDialogSpec(
                                title = "限速",
                                subtitle = "MB/s，两端共用；0 表示不限速",
                                initial = state.speedLimit,
                                min = 0,
                                max = 1000,
                                suffix = "MB/s",
                                onConfirm = onSpeedLimit,
                            ),
                        )
                    },
                )
            }
        }
        listOf("USB 数据线" to usb, "WLAN 无线" to wlan).forEach { (title, list) ->
            if (list.isNotEmpty()) {
                item {
                    Text(
                        title,
                        fontSize = 13.sp,
                        fontWeight = FontWeight.Bold,
                        color = HfxColors.current.onSurfaceVariantSummary,
                        modifier = Modifier.padding(start = 6.dp, top = 6.dp),
                    )
                }
                list.forEach { iface ->
                    item {
                        Card {
                            SwitchPreference(
                                checked = iface.enabled,
                                onCheckedChange = { checked -> onToggleInterface(iface.name, checked) },
                                // 显示「蓝牙共享网络」这种好认的名字，通道名仍然是 bt-pan / wlan0 当键
                                title = top.weixiansen574.hybridfilexfer.NetInterfaces.label(iface.name),
                                summary = iface.address.hostAddress + "   " + iface.name,
                            )
                            // 和 ServerService.startServer 的分通道数保持一致（同一个函数，设置改了两边一起变）
                            val channelCount = ServerService.channelsPerInterface(context, iface.name)
                            for (index in 1..channelCount) {
                                val channel = if (index == 1) iface.name else iface.name + "#" + index
                                SwitchPreference(
                                    checked = !state.disabledChannels.contains(channel),
                                    onCheckedChange = { checked -> onToggleChannel(channel, checked) },
                                    title = if (index == 1) "线路 1（主）" else "线路 " + index,
                                    summary = channel,
                                    enabled = iface.enabled,
                                )
                            }
                        }
                    }
                }
            }
        }
        item {
            EnvironmentCard(state)
        }
    }
}

/** 「连接」页顶部：现在连着哪几台电脑、各自用了几条通道、正在接收什么 */
@Composable
private fun ConnectedComputersCard(state: UiState) {
    val colorScheme = HfxColors.current
    val connected = state.connected
    Card {
        Column(modifier = Modifier.fillMaxWidth().padding(16.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Box(
                    modifier = Modifier.size(38.dp).clip(CircleShape)
                        .background(colorScheme.primary.copy(alpha = if (connected) 0.15f else 0.08f)),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = Icons.Rounded.PhonelinkRing,
                        contentDescription = null,
                        tint = if (connected) colorScheme.primary else colorScheme.onSurfaceVariantSummary,
                        modifier = Modifier.size(24.dp),
                    )
                }
                Spacer(Modifier.width(12.dp))
                Column(Modifier.weight(1f)) {
                    Text(
                        if (connected) "已连接 " + state.connections.size + " 台电脑" else "等待电脑连接",
                        fontSize = 17.sp,
                        fontWeight = FontWeight.Bold,
                    )
                    Text(
                        if (connected) state.channelCount.toString() + " 条通道" else "插上数据线，或在电脑上运行接收器",
                        fontSize = 12.sp,
                        color = colorScheme.onSurfaceVariantSummary,
                        modifier = Modifier.padding(top = 2.dp),
                    )
                }
            }
            // 每台电脑一张小卡：IP / 通道明细 / 当前传输
            state.connections.forEach { pc ->
                Column(
                    modifier = Modifier.fillMaxWidth().padding(top = 12.dp)
                        .clip(RoundedCornerShape(12.dp))
                        .background(colorScheme.surfaceVariant)
                        .padding(12.dp),
                ) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text(
                            pc.label,
                            fontSize = 15.sp,
                            fontWeight = FontWeight.Bold,
                            modifier = Modifier.weight(1f),
                        )
                        Text(
                            pc.channels.size.toString() + " 条通道",
                            fontSize = 12.sp,
                            color = colorScheme.onSurfaceVariantSummary,
                        )
                    }
                    Text(
                        pc.connectionLabel(),
                        fontSize = 12.sp,
                        color = colorScheme.onSurfaceVariantSummary,
                        modifier = Modifier.padding(top = 2.dp),
                    )
                    pc.details.forEach { detail ->
                        val parts = detail.split("\t")
                        val name = parts.getOrNull(0) ?: detail
                        val address = parts.getOrNull(1) ?: ""
                        val rate = when {
                            name.contains("wlan", ignoreCase = true) -> state.wifiRate
                            name.startsWith("USB") -> state.usbSpeed
                            else -> ""
                        }
                        val line = buildString {
                            append(name)
                            if (address.isNotEmpty()) {
                                append(" · ")
                                append(address)
                            }
                            if (rate.isNotEmpty()) {
                                append(" · ")
                                append(rate)
                            }
                        }
                        Text(
                            line,
                            fontSize = 11.sp,
                            color = colorScheme.onSurfaceVariantSummary,
                            maxLines = 1,
                            overflow = androidx.compose.ui.text.style.TextOverflow.Ellipsis,
                            modifier = Modifier.padding(top = 2.dp),
                        )
                    }
                    if (pc.transferring) {
                        val file = pc.fileName.substringAfterLast('/').substringAfterLast('\\')
                        val percent = if (pc.total > 0) (pc.done * 100 / pc.total).toInt() else 0
                        Text(
                            "接收中 " + percent + "% · " + file,
                            fontSize = 11.sp,
                            color = colorScheme.primary,
                            maxLines = 1,
                            overflow = androidx.compose.ui.text.style.TextOverflow.Ellipsis,
                            modifier = Modifier.padding(top = 4.dp),
                        )
                    }
                }
            }
        }
    }
}

/** 「连接」页底部：接收目录、权限、链路速率这些"看一眼"的信息 */
@Composable
private fun EnvironmentCard(state: UiState) {
    Card {
        Column(modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 12.dp)) {
            Text("环境", fontSize = 17.sp, fontWeight = FontWeight.Bold, modifier = Modifier.padding(bottom = 4.dp))
            InfoRow("接收目录", state.homeDir.ifEmpty { "未连接" })
            InfoRow("模式", modeLabel(state.mode))
            InfoRow("WLAN 协商速率", state.wifiRate.ifEmpty { "未连接 WLAN" })
            InfoRow("USB 协议", state.usbSpeed.ifEmpty { "无法读取（需要 ROOT 权限）" })
            InfoRow("ROOT 权限", state.rootState.ifEmpty { "未知" })
            InfoRow("SHELL（Shizuku）", state.shellState.ifEmpty { "未知" })
        }
    }
}

/**
 * 「配对与加密（实验）」开关。
 *
 * <p>状态直接读写 [Config]（不绕 UiState）：这个开关只影响握手路径，不影响任何已渲染的列表，
 * 所以没必要把整棵界面拖进重组。代价是它不走"改配置 → 广播"那条路，
 * 但配对开关本来就只在下次连接时生效。
 */
@Composable
private fun PairingSwitchPreference(activity: ComponentActivity) {
    val config = remember { Config.getInstance(activity) }
    var enabled by remember { mutableStateOf(config.isPairingEnabled()) }
    SwitchPreference(
        checked = enabled,
        onCheckedChange = { on ->
            enabled = on
            config.isPairingEnabled = on
        },
        title = "配对与加密（实验）",
        summary = "新电脑首次配对需在手机上确认；已配对的电脑之后会自动加密重连。",
    )
}

@Composable
private fun SettingsPage(
    activity: ComponentActivity,
    state: UiState,
    uiScale: Float,
    themeMode: Int,
    onThemeModeChange: (Int) -> Unit,
    uiStyle: Int,
    onUiStyleChange: (Int) -> Unit,
    dynamicColor: Boolean,
    onDynamicColorChange: (Boolean) -> Unit,
    onScaleChange: (Float) -> Unit,
    onSliderActiveChange: (Boolean) -> Unit,
    onAutoConnect: (Boolean) -> Unit,
    onModeChange: (Int) -> Unit,
    onOpenNumber: (NumberDialogSpec) -> Unit,
    onOpenUrl: (String) -> Unit,
    onBrowsePc: () -> Unit,
    onPickPushDir: () -> Unit,
    onTypePushDir: () -> Unit,
    onMaxConnections: (Int) -> Unit,
    onBoost: () -> Unit,
) {
    LazyColumn(
        modifier = Modifier.fillMaxSize(),
        contentPadding = PaddingValues(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 96.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item {
            Card {
                // 两个独立维度：风格（长什么样）+ 明暗（跟随系统/浅/深）。
                // 文案和下标的唯一来源是 HfxTheme / HfxStyle，别在别处再复制一份。
                OverlayDropdownPreference(
                    title = "界面风格",
                    summary = "MIUIX / Material 3",
                    items = HfxStyle.entries.map { it.label },
                    selectedIndex = uiStyle.coerceIn(0, HfxStyle.entries.size - 1),
                    onSelectedIndexChange = onUiStyleChange,
                )
                OverlayDropdownPreference(
                    title = "主题",
                    summary = "跟随系统 / 浅色 / 深色",
                    items = HfxTheme.modeLabels,
                    selectedIndex = themeMode.coerceIn(0, HfxTheme.modeLabels.size - 1),
                    onSelectedIndexChange = onThemeModeChange,
                )
                // 动态取色（Material You）：只在 Material 3 风格下出现。
                // MIUIX 分支必须逐像素保持现状 —— 多一行都不行，所以整块是 if 掉的。
                if (uiStyle == 1) {
                    val canDynamic = android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.S
                    SwitchPreference(
                        checked = dynamicColor,
                        onCheckedChange = onDynamicColorChange,
                        title = "动态取色",
                        // 不支持就别装支持：没这个系统能力就写清楚，不伪造一套取色
                        summary = if (canDynamic) {
                            "取系统壁纸的主色（回到本应用时更新，换壁纸后不会立刻变）"
                        } else {
                            "Android 12（API 31）起支持，本机系统版本不支持"
                        },
                        enabled = canDynamic,
                    )
                }
                SwitchPreference(
                    checked = state.autoConnect,
                    onCheckedChange = onAutoConnect,
                    title = "自动连接",
                    summary = "后台一直等待电脑连接（通知栏常驻）",
                )
                // 配对与加密（实验）：默认关。打开后连进来的电脑要先用六位码确认，
                // 之后控制通道与传输通道都走 AES-256-GCM 记录层。
                //
                // 限制直接写在说明里，不藏在代码注释里：确认框是应用自己的界面，
                // 手机锁屏或在别的页面时它根本不会显示 —— 用户必须知道这一点。
                PairingSwitchPreference(activity)
                // 全局悬浮窗：接收时在别的应用上也能看到进度（需要系统"显示在其他应用上层"权限）
                SwitchPreference(
                    checked = android.provider.Settings.canDrawOverlays(activity),
                    onCheckedChange = { enabled ->
                        if (enabled && !android.provider.Settings.canDrawOverlays(activity)) {
                            try {
                                activity.startActivity(
                                    android.content.Intent(
                                        android.provider.Settings.ACTION_MANAGE_OVERLAY_PERMISSION,
                                        android.net.Uri.parse("package:" + activity.packageName),
                                    ),
                                )
                            } catch (_: Exception) {
                            }
                        }
                    },
                    title = "全局悬浮窗",
                    summary = "接收文件时在其他应用上也显示进度（需在系统里允许悬浮窗）",
                )
                OverlayDropdownPreference(
                    title = "连接模式",
                    summary = "IO 服务的启动方式",
                    items = listOf("正常", "ROOT", "ADB"),
                    selectedIndex = state.mode.coerceIn(0, 2),
                    onSelectedIndexChange = onModeChange,
                )
                // 「榨干 IO」：不想等主页那个自动弹出的引导时，从这里随时再打开一次
                // （同一个 BoostDialog：列出还没开的通道/网卡，一键跳到对应的系统设置）
                ArrowPreference(
                    title = "榨干 IO",
                    summary = "把还没开的通道逐个打开，速度还能再快一截",
                    endActions = { ActionText("试试") },
                    onClick = onBoost,
                )
                // 无级拖动 + 吸附到 80/90/100/110 四个刻度点；
                // 拖动过程中只更新本地值，松手后才真正应用缩放（实时缩放会拖慢整页重排）。
                // 外面套一层只观察不消费的手势，拖动期间暂停 Pager 横滑。
                var dragScale by remember(uiScale) { mutableStateOf(uiScale) }
                Box(
                    modifier = Modifier.pointerInput(Unit) {
                        awaitEachGesture {
                            awaitFirstDown(requireUnconsumed = false, pass = PointerEventPass.Initial)
                            onSliderActiveChange(true)
                            waitForUpOrCancellation(pass = PointerEventPass.Initial)
                            onSliderActiveChange(false)
                        }
                    },
                ) {
                    SliderPreference(
                        value = dragScale,
                        onValueChange = { raw -> dragScale = raw },
                        onValueChangeFinished = {
                            val snapped = (dragScale * 10f).roundToInt() / 10f
                            dragScale = snapped
                            onScaleChange(snapped)
                        },
                        title = "界面缩放",
                        summary = "调整全局显示比例（80% - 110%）",
                        valueText = (dragScale * 100).roundToInt().toString() + "%",
                        valueRange = 0.8f..1.1f,
                        steps = 0,
                        keyPoints = listOf(0.8f, 0.9f, 1.0f, 1.1f),
                        showKeyPoints = true,
                        magnetThreshold = 0.03f,
                        onClick = {
                            onOpenNumber(
                                NumberDialogSpec(
                                    title = "界面缩放",
                                    subtitle = "80% - 110%",
                                    initial = (uiScale * 100).roundToInt(),
                                    min = 80,
                                    max = 110,
                                    suffix = "%",
                                    onConfirm = { value -> onScaleChange(value / 100f) },
                                ),
                            )
                        },
                    )
                }
                ArrowPreference(
                    title = "最多连接电脑数",
                    summary = "每台电脑占用约 8 MiB 缓冲；同时连接多台时按这个上限",
                    endActions = { ActionText(state.maxConnections.toString() + " 台") },
                    onClick = {
                        onOpenNumber(
                            NumberDialogSpec(
                                title = "最多连接电脑数",
                                subtitle = "1 - 5 台",
                                initial = state.maxConnections,
                                min = 1,
                                max = 5,
                                suffix = "台",
                                onConfirm = onMaxConnections,
                            ),
                        )
                    },
                )
                ArrowPreference(
                    title = "电脑推送保存到",
                    summary = if (state.pushDir.isNotEmpty()) state.pushDir else "默认：Download/HybridFileXfer",
                    endActions = { ActionText("选择") },
                    onClick = onPickPushDir,
                )
                ArrowPreference(
                    title = "手动指定保存路径",
                    summary = "系统选择器不让选的目录（如存储根目录）可以用这里手输",
                    endActions = { ActionText("输入") },
                    onClick = onTypePushDir,
                )
                ArrowPreference(
                    title = "浏览电脑文件夹",
                    summary = if (state.absDir.isEmpty()) "点此在手机上浏览并选择电脑的接收目录" else state.absDir,
                    endActions = { ActionText("浏览") },
                    onClick = onBrowsePc,
                )
            }
        }
        item {
            Card {
                ArrowPreference(
                    title = "原项目 GitHub 主页",
                    summary = "weixiansen574/HybridFileXfer",
                    onClick = { onOpenUrl("https://github.com/weixiansen574/HybridFileXfer") },
                )
                ArrowPreference(
                    title = "获取更新",
                    summary = "在 GitHub Releases 查看最新版本",
                    onClick = { onOpenUrl("https://github.com/" + state.updateRepo + "/releases") },
                )
            }
        }
        item {
            SurfaceCard(corner = 16.dp) {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(16.dp),
                    verticalAlignment = Alignment.Top,
                ) {
                    Box(
                        modifier = Modifier.size(44.dp).clip(CircleShape).background(HfxColors.current.primary.copy(alpha = 0.15f)),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(Icons.Rounded.PhonelinkRing, contentDescription = null, tint = HfxColors.current.primary, modifier = Modifier.size(26.dp))
                    }
                    Spacer(Modifier.width(12.dp))
                    Column {
                        Text("多轨快传", fontSize = 16.sp, fontWeight = FontWeight.Bold)
                        Text("版本 " + versionName(activity), fontSize = 12.sp, color = HfxColors.current.onSurfaceVariantSummary, modifier = Modifier.padding(top = 2.dp))
                        Text("原项目作者：weixiansen574", fontSize = 12.sp, color = HfxColors.current.onSurfaceVariantSummary, modifier = Modifier.padding(top = 10.dp))
                        Text("当前作者：nilnan & DeepSeek-V4.1-Flash-1017 & GPT-6.2 Sol", fontSize = 12.sp, color = HfxColors.current.onSurfaceVariantSummary, modifier = Modifier.padding(top = 4.dp))
                    }
                }
            }
        }
    }
}

private fun versionName(context: Context): String {
    return try {
        context.packageManager.getPackageInfo(context.packageName, 0).versionName ?: ""
    } catch (e: Exception) {
        ""
    }
}

private fun openUrl(context: Context, url: String) {
    try {
        context.startActivity(Intent(Intent.ACTION_VIEW, android.net.Uri.parse(url)))
    } catch (_: Exception) {
    }
}

private fun hasStoragePermission(context: Context): Boolean {
    return if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.R) {
        android.os.Environment.isExternalStorageManager()
    } else {
        context.checkSelfPermission(android.Manifest.permission.WRITE_EXTERNAL_STORAGE) ==
            android.content.pm.PackageManager.PERMISSION_GRANTED
    }
}
