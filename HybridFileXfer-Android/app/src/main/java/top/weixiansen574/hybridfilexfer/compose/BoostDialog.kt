package top.weixiansen574.hybridfilexfer.compose

import android.content.Context
import android.content.Intent
import android.provider.Settings
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import top.weixiansen574.hybridfilexfer.NetInterfaces
import top.weixiansen574.hybridfilexfer.compose.design.ArrowPreference
import top.weixiansen574.hybridfilexfer.compose.design.Button
import top.weixiansen574.hybridfilexfer.compose.design.ButtonDefaults
import top.weixiansen574.hybridfilexfer.compose.design.Card
import top.weixiansen574.hybridfilexfer.compose.design.hfxDialogShape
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
 * 「榨干 IO」引导。
 *
 * <p>多条通道就是多条并行的水管：Wi-Fi、USB 数据线、USB 网络共享、蓝牙共享网络各是一条。
 * 普通用户不知道要去哪开这些开关，所以打开应用时问一句，点「确定」就一条条领着开，
 * 每开好一条这里轮询网卡自动打勾，最后再告诉用户多了几条通道。
 *
 * <p>蓝牙那条额外先走一遍最高权限尝试（su → shell），root 能直接开的就不用用户动手。
 */
private class BoostSlot(
    val key: String,
    val title: String,
    val reason: String,
    /** 这条链路现在可用吗（每次探测都重新枚举网卡） */
    val ready: (Context) -> Boolean,
    /** 直达对应的系统设置页；返回 false 表示系统里没有对应开关（比如 USB 数据线） */
    val open: (Context) -> Boolean,
    /** 最高权限尝试（root / shell），失败不影响后续 */
    val kick: (() -> Unit)? = null,
    /**
     * 自动开不成时补一句「为什么」，填了就显示在「XX 自动打开失败」后面。
     *
     * <p>USB 网络共享是唯一一条**明知会失败**的：这台 MIUI 的 UsbService 对
     * `setCurrentFunctions` 一律抛 IllegalArgumentException（连 `adb,mtp` 这种无害组合都拒绝），
     * 拿真 root 跑也一样（`u:r:su:s0` + uid 0，SELinux 无 avc），是系统层面的策略，
     * 不是权限不够。不写清楚的话用户会以为是应用没做好。
     */
    val autoFailNote: String? = null,
)

private fun interfaceNames(ctx: Context): List<String> = try {
    NetInterfaces.enumerate(ctx).map { it.name }
} catch (e: Throwable) {
    emptyList()
}

private fun anyOf(names: List<String>, vararg prefixes: String): Boolean =
    names.any { name -> prefixes.any { name.lowercase().startsWith(it) } }

private fun startActivityQuietly(ctx: Context, intent: Intent): Boolean = try {
    ctx.startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    true
} catch (e: Throwable) {
    false
}

/** 用 root 跑一句命令；拿不到 root 就返回 false，不抛异常 */
private fun runSu(cmd: String): Boolean = try {
    val process = Runtime.getRuntime().exec(arrayOf("su", "-c", cmd))
    val finished = process.waitFor(4, java.util.concurrent.TimeUnit.SECONDS)
    val out = process.inputStream.bufferedReader().readText().trim()
    val err = process.errorStream.bufferedReader().readText().trim()
    // 以前这里打的是 finished（进程收没收到）而不是退出码，"-> true" 看着像成功、
    // 其实命令返回非 0 —— 排查 svc usb 那条时就被这行日志带偏过
    val code = if (finished) process.exitValue() else -1
    android.util.Log.i("HFXBoost", "su -c \"" + cmd + "\" exit=" + code + " out=" + out + " err=" + err)
    code == 0
} catch (e: Throwable) {
    android.util.Log.i("HFXBoost", "su -c \"" + cmd + "\" failed: " + e.message)
    false
}

/**
 * 没 root 就退到 Shizuku/adb（shell 身份）跑同一条命令。
 * Shizuku.newProcess 是隐藏 API，UsbSpeed.kt 里也是反射调的。
 */
private fun runShizuku(cmd: String): Boolean = try {
    if (!rikka.shizuku.Shizuku.pingBinder()) {
        false
    } else if (rikka.shizuku.Shizuku.checkSelfPermission() != android.content.pm.PackageManager.PERMISSION_GRANTED) {
        false
    } else {
        val method = rikka.shizuku.Shizuku::class.java.getDeclaredMethod(
            "newProcess",
            Array<String>::class.java,
            Array<String>::class.java,
            String::class.java,
        )
        method.isAccessible = true
        val process = method.invoke(null, arrayOf("sh", "-c", cmd), null, null) as rikka.shizuku.ShizukuRemoteProcess
        process.inputStream.bufferedReader().readText()
        process.waitFor()
        val code = process.exitValue()
        android.util.Log.i("HFXBoost", "shizuku 「" + cmd + "」 -> " + code)
        code == 0
    }
} catch (e: Throwable) {
    android.util.Log.i("HFXBoost", "shizuku 「" + cmd + "」 failed: " + e.message)
    false
}

/** 先 root，再 Shizuku/adb；两条路都不通就当没权限 */
private fun runShell(cmd: String): Boolean = runSu(cmd) || runShizuku(cmd)

/**
 * 现在能用哪种高权限，返回给用户看的名字（都没有返回 null）。
 *
 * <p>弹窗要照着这个结果说人话：有权限就说「已用 ROOT 自动打开」，没有就说「只能手动开」。
 * 探测本身会起一个 su 进程（没 root 时会等到 4 秒超时），所以**只能在 IO 线程调**。
 */
private fun detectPrivilege(): String? {
    // 复用 PrivCheck（设置页那行「ROOT 已授权 / 未授权」用的就是它）：
    // 它带 30 秒缓存，不会因为弹窗一来就再弹一次 SukiSU 授权框。
    // 状态字符串翻成人话这一步放在 BoostPrivilege 里，好在单测里直接断言
    return BoostPrivilege.of(PrivCheck.rootStatus(), PrivCheck.shizukuStatus())
}

private fun buildSlots(): List<BoostSlot> = listOf(
    BoostSlot(
        key = "wifi",
        title = "Wi-Fi",
        reason = "接上一个路由器，能开 4 条通道",
        ready = { ctx -> anyOf(interfaceNames(ctx), "wlan", "wifi") },
        open = { ctx -> startActivityQuietly(ctx, Intent(Settings.ACTION_WIFI_SETTINGS)) },
        kick = {
            runShell("svc wifi enable")
            runShell("cmd wifi set-wifi-enabled enabled")
        },
    ),
    BoostSlot(
        key = "usb",
        title = "USB 数据线",
        reason = "插上线，电脑端能多用 2 条通道",
        ready = { ctx -> anyOf(interfaceNames(ctx), "usb_adb") },
        open = { _ -> false },
        // 线插着但 USB 调试关着的话，有 root / adb 权限就能直接打开
        kick = { runShell("settings put global adb_enabled 1") },
    ),
    BoostSlot(
        key = "rndis",
        title = "USB 网络共享",
        reason = "在「个人热点」里打开，USB 线上再多 2 条通道",
        ready = { ctx -> anyOf(interfaceNames(ctx), "rndis", "usb0", "usb1") },
        open = { ctx ->
            startActivityQuietly(ctx, Intent("android.settings.TETHER_SETTINGS"))
                || startActivityQuietly(ctx, Intent(Settings.ACTION_WIRELESS_SETTINGS))
        },
        autoFailNote = "系统的 USB 功能开关不让应用和 root 动，只能你手点",
        kick = {
            // 一定要把 rndis **和 adb 一起**挂上：只挂 rndis 会把调试口顶掉，
            // USB_ADB 那两条通道跟着消失 —— 等于用 2 条换 2 条，白折腾。
            // 所以这里**不做**「失败就退回只挂 rndis」的兜底：兜底一旦执行，adb 就断了，
            // 用户手机上的 USB 调试也跟着没了（还得重新插线）。这条 ROM 不认这个写法就老实失败，
            // 弹窗里会显示「自动打开失败」并让他去系统设置里手动开。
            // 只用 svc：这台机器上 `cmd usb` 直接报 "No shell command implementation."，
            // 多试一次只会多一条误导日志（而且它退出 0，"成功"是假的）
            runShell("svc usb setFunctions rndis,adb")
        },
    ),
    // 蓝牙共享网络（bt-pan）不参与传输了：实测只有 0.2~0.3 MB/s，多轨切分时它是最慢那条，
    // 收尾要等它、还占一个通道名额，得不偿失（NetInterfaces.enumerate 已经把它过滤掉）。
    // 所以这里也不再引导用户去开蓝牙网络共享。
)

/** 还有没有可开的链路（全开了就不弹这个引导） */
internal fun boostHasRoom(ctx: Context): Boolean = buildSlots().any { !it.ready(ctx) }

/**
 * @param autoBoost 是用户特意点进来的（设置 →「榨干 IO」）还是主页自己冒出来的。
 *   两个入口**都**要用户点「确定」才去动系统开关 —— 弹窗出现、探到 ROOT 权限、
 *   授权回调、界面重建都不算确认（判据在 BoostOpenGate 里，见它的单测）。
 *   这个参数只影响那句提示的措辞，不放行任何东西。
 */
@Composable
internal fun BoostDialog(
    visible: Boolean,
    autoBoost: Boolean = false,
    onDismiss: () -> Unit,
    onDismissForever: () -> Unit,
) {
    if (!visible) {
        return
    }
    val ctx = LocalContext.current
    val colorScheme = HfxColors.current
    // 每秒重新探一次网卡：用户从设置页回来，这里自己就更新了
    var tick by remember { mutableIntStateOf(0) }
    LaunchedEffect(Unit) {
        while (true) {
            delay(1000)
            tick++
        }
    }
    val slots = remember(tick) { buildSlots() }
    val missing = remember(tick) { slots.filter { !it.ready(ctx) } }
    // 进入逐条引导后才开始走流程；只引导还缺的那几条
    var guiding by remember { mutableStateOf(false) }
    var index by remember { mutableIntStateOf(0) }
    var kicked by remember { mutableStateOf(false) }
    /** 子窗口里「一键开启」逐条补开：已经试过的下标记在这里，同一条不重复跑 kick */
    var triedSlots by remember { mutableStateOf<Set<Int>>(emptySet()) }
    val kickScope = rememberCoroutineScope()
    /**
     * 现在能用哪种高权限（"ROOT" / "Shizuku（ADB）" / null）：探测一次，整张卡片都照着它说人话。
     *
     * <p>探测本身不开通道：要不要跑 [BoostSlot.kick]（svc wifi enable / svc usb setFunctions rndis,adb …）
     * 只由 [gate] 说了算，这里只负责把「确定」和探测结果喂给它。
     */
    var privilege by remember { mutableStateOf<String?>(null) }
    var probing by remember { mutableStateOf(true) }
    /** 每条链路自动打开的结果（key → 复探后是否真的起来了） */
    var autoResult by remember { mutableStateOf<Map<String, Boolean>>(emptyMap()) }
    var autoRan by remember { mutableStateOf(false) }
    /**
     * 确认闸门：自动开通道的唯一放行条件（判据在 BoostOpenGate 里，单测直接覆盖）。
     *
     * <p>用 remember 而不是 rememberSaveable：Activity 重建 / 界面恢复后一律回到「没确认过」，
     * 重建既不会重复开一遍，也不能把「没点确定」变成「点过了」。
     */
    val gate = remember { BoostOpenGate() }
    /** 点「确定」之后 +1：这是触发自动开通道的唯一信号（0 = 还没确认） */
    var openToken by remember { mutableIntStateOf(0) }
    /**
     * 关掉弹窗（取消 / 返回 / 点弹窗外 / 「稍后」/「好」）：先把闸门关死再交给调用方。
     *
     * <p>关窗不等于关掉已经发出的 su，所以确认和还没领走的许可都要在这里作废 ——
     * 用户点过「确定」又马上关窗时，那遍自动开也不能再跑。
     */
    val closeDialog: () -> Unit = {
        gate.dismiss()
        onDismiss()
    }
    LaunchedEffect(Unit) {
        val level = withContext(Dispatchers.IO) { detectPrivilege() }
        privilege = level
        probing = false
        // 弹窗出现只是「出现」：闸门把它记成入口来源，不当确认
        gate.onShown(autoBoost)
    }
    // 自动开通道：只有闸门给了这一次性许可，才会真的去跑 su / adb
    LaunchedEffect(openToken, probing, privilege) {
        if (probing) {
            return@LaunchedEffect
        }
        if (!gate.acquireOpenPermit(privilege)) {
            return@LaunchedEffect
        }
        // 只自动推「还缺、并且写了 kick」的那几条（USB 数据线没插就什么也做不了）
        val todo = buildSlots().filter { !it.ready(ctx) && it.kick != null }
        if (todo.isEmpty()) {
            autoRan = true
            return@LaunchedEffect
        }
        val result = withContext(Dispatchers.IO) {
            todo.forEach { it.kick?.invoke() }
            // 网卡起来要一会儿（rndis 尤其慢），等一拍再复探，别刚开完就判失败
            delay(900)
            val map = LinkedHashMap<String, Boolean>()
            todo.forEach { map[it.key] = it.ready(ctx) }
            map
        }
        autoResult = result
        autoRan = true
        // 自动这一遍已经跑过了，逐条引导里别再重复 su
        kicked = true
        tick++
    }
    if (guiding) {
        LaunchedEffect(guiding, index, tick) {
            if (index < missing.size && missing[index].ready(ctx)) {
                index += 1
            }
        }
    }
    Dialog(
        onDismissRequest = closeDialog,
        properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
    ) {
        androidx.compose.foundation.layout.Box(
            modifier = Modifier.fillMaxSize().background(Color.Transparent).clickable { closeDialog() },
            contentAlignment = Alignment.Center,
        ) {
            Column(
                modifier = Modifier.width(330.dp).clip(hfxDialogShape())
                    .background(colorScheme.surfaceContainer).clickable { }
                    .verticalScroll(rememberScrollState())
                    .padding(20.dp),
            ) {
                Text("把通道开满", fontSize = 19.sp, fontWeight = FontWeight.Bold)
                Text(
                    if (guiding) {
                        "一条一条来：点「打开设置」开好，回来这里会自动打勾。"
                    } else {
                        "现在 " + (slots.size - missing.size) + "/" + slots.size + " 条链路可用。" +
                            "都打开的话，多轨快传能同时用上它们，传输更快更抗干扰。"
                    },
                    fontSize = 13.sp,
                    color = colorScheme.onSurfaceVariantSummary,
                    modifier = Modifier.padding(top = 8.dp),
                )
                // 「用的是哪条高权限、有没有已经帮你开了」——一句话讲清楚，别让人猜
                if (!probing) {
                    Text(
                        when {
                            privilege == null ->
                                "没有 ROOT / Shizuku 权限：下面这些只能手动开。" +
                                    "想一键自动开，就把设置 →「连接模式」换成 ROOT 或 ADB 再来一次。"
                            autoRan -> "已检测到 " + privilege + " 权限：缺的链路已经按你点的「确定」开过一遍了，开好的下面打了 ✓。"
                            autoBoost -> "已检测到 " + privilege + " 权限：点「确定」就照办 —— 缺的这几条直接帮你打开" +
                                "（会动系统开关：Wi-Fi、USB 调试开关等）；不点就什么都不动。"
                            else -> "已检测到 " + privilege + " 权限：点「确定」我才动手，帮你把缺的这几条打开" +
                                "（会动系统开关：Wi-Fi、USB 调试开关等）；不点、或者关掉这个弹窗，都一点都不动。"
                        },
                        fontSize = 11.sp,
                        color = colorScheme.onSurfaceVariantSummary,
                        modifier = Modifier.padding(top = 6.dp),
                    )
                }
                Spacer(Modifier.height(12.dp))
                if (!guiding) {
                    // 总览：哪条已就绪、哪条还缺
                    slots.forEach { slot ->
                        val ok = slot.ready(ctx)
                        Row(
                            modifier = Modifier.fillMaxWidth().padding(vertical = 5.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text(if (ok) "✓" else "○", fontSize = 14.sp, color = if (ok) colorScheme.primary else colorScheme.onSurfaceVariantSummary)
                            Column(Modifier.padding(start = 8.dp)) {
                                Text(slot.title, fontSize = 14.sp)
                                Text(
                                    when {
                                        // 这条是刚刚用高权限开起来的：说清楚是谁开的
                                        ok && autoResult.containsKey(slot.key) ->
                                            "已就绪 · 刚才用 " + (privilege ?: "高权限") + " 自动打开"
                                        ok -> "已就绪"
                                        // 推过但没起来（没插线 / 系统不让开）：退回手动
                                        autoResult[slot.key] == false ->
                                            (privilege ?: "高权限") + " 自动打开失败" +
                                                (slot.autoFailNote?.let { "（" + it + "）" } ?: "") +
                                                "，" + slot.reason
                                        else -> slot.reason
                                    },
                                    fontSize = 11.sp,
                                    color = colorScheme.onSurfaceVariantSummary,
                                )
                            }
                        }
                    }
                } else if (index < missing.size) {
                    val slot = missing[index]
                    Text(
                        (index + 1).toString() + "/" + missing.size + " · " + slot.title,
                        fontSize = 15.sp,
                        fontWeight = FontWeight.Bold,
                    )
                    Text(slot.reason, fontSize = 12.sp, color = colorScheme.onSurfaceVariantSummary, modifier = Modifier.padding(top = 6.dp))
                    Text(
                        "开好之后回到这里会自动打勾，也可以点「跳过」。",
                        fontSize = 12.sp,
                        color = colorScheme.onSurfaceVariantSummary,
                        modifier = Modifier.padding(top = 6.dp),
                    )
                    // 「一键开启」只活在子窗口里（＝用户已经点过「确定」）：
                    // 点确定前这段代码根本不会渲染，所以不存在"先冒出来再被收回去"那一闪。
                    // 探测中、没权限、等待授权、取消/重建之后，BoostDialogUi 一律给 false。
                    if (BoostDialogUi.oneTapOpenVisible(probing, privilege, missing.size, gate)) {
                        val canKick = BoostDialogUi.oneTapOpenEnabled(
                            index, triedSlots, probing, privilege, missing.size, gate,
                        )
                        Button(
                            onClick = {
                                if (canKick) {
                                    // 同一条只补开一次：记下来，按钮随后变灰（逐条往下走）
                                    triedSlots = triedSlots + index
                                    kickScope.launch {
                                        withContext(Dispatchers.IO) { slot.kick?.invoke() }
                                        tick++
                                    }
                                }
                            },
                            enabled = canKick,
                            colors = ButtonDefaults.Primary,
                            modifier = Modifier.fillMaxWidth().padding(top = 10.dp),
                        ) {
                            Text("用 " + privilege + " 一键开启")
                        }
                    }
                    // 到这一条就先用 root / adb 试一遍（试过就不重复试）；
                    // su 会阻塞几秒，必须丢到 IO 线程，否则主线程卡住会 ANR。
                    // 两条前置：确认过（闸门）+ 权限真的到手 —— 没权限就别起 su，
                    // 否则跑出一条 su 就等于又冒一个 SukiSU 授权框，绕回了「没确认也动系统开关」
                    LaunchedEffect(index) {
                        if (!kicked) {
                            kicked = true
                            val slot = missing.getOrNull(index)
                            if (gate.hasConfirmed() && privilege != null) {
                                withContext(Dispatchers.IO) { slot?.kick?.invoke() }
                            }
                            tick++
                        }
                    }
                    Row(modifier = Modifier.fillMaxWidth().padding(top = 14.dp), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                        TextButton(
                            text = "跳过",
                            onClick = { index += 1 },
                            modifier = Modifier.weight(1f),
                        )
                        Button(
                            onClick = {
                                if (!slot.open(ctx)) {
                                    index += 1
                                }
                            },
                            modifier = Modifier.weight(1f),
                        ) {
                            Text("打开设置")
                        }
                    }
                } else {
                    Text("完成", fontSize = 15.sp, fontWeight = FontWeight.Bold)
                    Text(
                        "能用上的链路都开了，回到主页看看通道数有没有变多。",
                        fontSize = 12.sp,
                        color = colorScheme.onSurfaceVariantSummary,
                        modifier = Modifier.padding(top = 6.dp),
                    )
                    Row(modifier = Modifier.fillMaxWidth().padding(top = 14.dp)) {
                        Button(onClick = closeDialog, modifier = Modifier.weight(1f)) { Text("好") }
                    }
                }
                if (!guiding) {
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(top = 16.dp),
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        // 「不再提示」单独放一行：325dp 宽度里三个按钮挤在一起，
                        // 「不再提示」四个字会被压成两行，看着别扭
                        TextButton(text = "稍后", onClick = closeDialog, modifier = Modifier.weight(1f))
                        Button(
                            onClick = {
                                guiding = true
                                index = 0
                                kicked = true
                                // 高权限那一遍由上面那个 LaunchedEffect 跑（闸门放行才跑）；
                                // 没有权限 / 自动没开成的，这里只负责逐条领去系统设置手动开
                                if (gate.confirm()) openToken += 1
                            },
                            modifier = Modifier.weight(1f),
                            // 「确定」是主色按钮：和下面两颗灰色的「稍后」「不再提示」拉开层级
                            colors = if (BoostDialogUi.emphasis(BoostDialogUi.Action.CONFIRM) == BoostDialogUi.Emphasis.PRIMARY) {
                                ButtonDefaults.Primary
                            } else {
                                null
                            },
                        ) {
                            Text("确定")
                        }
                    }
                    TextButton(
                        text = "不再提示",
                        onClick = {
                            gate.dismiss()
                            onDismissForever()
                        },
                        modifier = Modifier.fillMaxWidth().padding(top = 4.dp),
                    )
                }
            }
        }
    }
}

