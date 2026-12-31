package top.weixiansen574.hybridfilexfer.compose

import top.weixiansen574.hybridfilexfer.ServerService
import top.weixiansen574.hybridfilexfer.core.HFXService
import top.weixiansen574.hybridfilexfer.droidcore.HFXServer
import java.util.HashMap
import kotlin.math.min

/** 紧凑进度窗一帧要画的内容：哪个连接、哪个方向、以及给 ReceiveProgressPanel 的真实 UiState。 */
internal data class ConnectionProgress(
    val connectionId: Int,
    val sending: Boolean,
    val state: UiState,
)

/**
 * 连接级传输（手动发送/接收、←复制拉取、电脑推送自动拉取）的只读进度源。
 *
 * <p>只读服务侧真值：
 *  - `HFXServer.isTransferring()` 决定现在有没有传输（没有就返回 null，窗口直接收尾）；
 *  - `sendProgress` / `blockProgress` 的按块快照（方向由当前有数据的那本账本判断，同文件先后不变）；
 *  - `server.trafficSnapshot()` 的各通道累计字节（通道行 + 相邻采样差做真实通道速率）；
 *  - `HFXService.verifyDoneBytes()/verifyTotalBytes()` 的收尾校验进度。
 *
 * <p><b>不读</b> `GlobalTransferOverlay.sendSnapshot`：那是双窗口界面最近 2.5 秒的上报缓存，
 * 界面收起/进程重建就过期；也不伪造任何数字。两个文件切换的空窗保留上一帧真实值，
 * 等下一文件第一块到达再更新；真正收尾（isTransferring=false）立刻返回 null。
 */
internal class ConnectionProgressReader(val requestedConnectionId: Int) {
    private var lockedConnectionId: Int = if (requestedConnectionId >= 0) requestedConnectionId else -1
    private var lastSending: Boolean? = null
    private var lastUi: UiState? = null
    private var lastState: ConnectionProgress? = null
    private val previousBytes = HashMap<String, Long>()
    private val shownBytes = HashMap<String, Long>()
    private val smoothedSpeed = HashMap<String, Long>()
    private var previousAt = 0L

    /** @return null = 当前没有活动中的连接级传输（调用方应该关窗，不能凭空造进度） */
    fun read(nowElapsed: Long): ConnectionProgress? {
        val servers = try {
            ServerService.getConnections()
        } catch (_: Throwable) {
            emptyList()
        }
        val server = pickActiveServer(servers)
        if (server == null) {
            resetAll()
            return null
        }
        if (lockedConnectionId != server.id) {
            lockedConnectionId = server.id
            resetSampling()
        }
        val dt = if (previousAt == 0L) 0L else (nowElapsed - previousAt).coerceAtLeast(0L)
        previousAt = nowElapsed
        val send = try { server.sendProgress.snapshot() } catch (_: Throwable) { null }
        val recv = try { server.blockProgress.snapshot() } catch (_: Throwable) { null }
        val sendHasData = send != null && send.totalSize > 0L
        val recvHasData = recv != null && recv.totalSize > 0L
        val prevSending = lastSending
        val sending: Boolean = when {
            sendHasData && !recvHasData -> true
            recvHasData && !sendHasData -> false
            prevSending != null -> prevSending
            else -> false
        }
        val snapshot = if (sending) send else recv
        val paused = try { server.isTransferPaused } catch (_: Throwable) { false }
        val label = try { server.displayName } catch (_: Throwable) { "" }.orEmpty()
        if (snapshot == null || snapshot.totalSize <= 0L) {
            // 已经开始传（isTransferring=true）但第一块还没记账 / 文件切换间隙：保留上一帧真实值
            val kept = lastState
            if (kept != null) {
                val updated = kept.copy(state = kept.state.copy(xferPaused = paused))
                lastState = updated
                lastSending = sending
                return updated
            }
            val placeholder = UiState(
                xferActive = true,
                xferName = "",
                xferDone = 0L,
                xferTotal = 0L,
                xferBytes = 0L,
                xferPaused = paused,
                xferCount = 1,
                xferLabel = label,
                xferId = server.id,
            )
            val cp = ConnectionProgress(server.id, sending, placeholder)
            lastState = cp
            lastSending = sending
            return cp
        }
        val rawTotal = snapshot.totalSize
        val rawDone = min(snapshot.doneBytes, rawTotal)
        val dataPhaseDone = rawTotal > 0L && rawDone >= rawTotal
        var done = rawDone
        var total = rawTotal
        var note = ""
        if (dataPhaseDone) {
            val vTotal = try { HFXService.verifyTotalBytes() } catch (_: Throwable) { 0L }
            val vDone = try { HFXService.verifyDoneBytes() } catch (_: Throwable) { 0L }
            if (vTotal > 0L && vDone in 0L until vTotal) {
                done = vDone.coerceIn(0L, vTotal)
                total = vTotal
                note = "校验中 ${done * 100 / vTotal}%"
            } else {
                note = "等待电脑校验…"
            }
        }
        val traffic = try { server.trafficSnapshot() } catch (_: Throwable) { emptyList() }
        val channels = ArrayList<ChannelStat>(traffic.size)
        for (ch in traffic) {
            val raw = if (sending) ch.uploaded else ch.downloaded
            val before = previousBytes[ch.name]
            previousBytes[ch.name] = raw
            // 收尾时核心会把通道累计值清零：显示过的字节不能跟着抹回去
            val held = maxOf(shownBytes[ch.name] ?: 0L, raw)
            shownBytes[ch.name] = held
            val instant = if (before != null && raw >= before && dt > 0L) (raw - before) * 1000L / dt else 0L
            val lastSpeed = smoothedSpeed[ch.name] ?: 0L
            val speed = if (paused || dataPhaseDone) 0L
            else (lastSpeed + (instant - lastSpeed) * dt / 1000L).coerceAtLeast(0L)
            smoothedSpeed[ch.name] = speed
            channels.add(ChannelStat(ch.name, held, speed, finished = dataPhaseDone))
        }
        val segments = if (snapshot.doneBytes > 0L) {
            snapshot.segments.map { seg ->
                SegInfo(
                    owner = seg.owner,
                    start = seg.start,
                    end = seg.end,
                    filled = if (rawDone >= rawTotal) 1f else seg.filled,
                )
            }
        } else {
            emptyList()
        }
        // currentPath 在账本对象上（快照只有数字）；方向和刚取的快照保持一致
        val book = if (sending) server.sendProgress else server.blockProgress
        val name = try { book.currentPath() } catch (_: Throwable) { "" }.orEmpty()
            .ifEmpty { lastUi?.xferName ?: "" }
        val state = UiState(
            xferActive = true,
            xferName = name,
            xferDone = done,
            xferTotal = total,
            xferBytes = done,
            xferCount = 1,
            xferId = server.id,
            xferPaused = paused,
            xferLabel = label,
            xferSegments = segments,
            xferChannels = channels,
            xferNote = note,
        )
        lastSending = sending
        lastUi = state
        val cp = ConnectionProgress(server.id, sending, state)
        lastState = cp
        return cp
    }

    private fun pickActiveServer(servers: List<HFXServer>): HFXServer? {
        if (requestedConnectionId >= 0) {
            // 通知点击时带的连接号：只认这一条连接；它不在了就是这次传输结束了
            return servers.firstOrNull { it.id == requestedConnectionId && it.isTransferring }
        }
        val locked = lockedConnectionId
        if (locked >= 0) {
            val hit = servers.firstOrNull { it.id == locked && it.isTransferring }
            if (hit != null) return hit
        }
        return servers.firstOrNull { it.isTransferring }
    }

    private fun resetSampling() {
        previousBytes.clear()
        shownBytes.clear()
        smoothedSpeed.clear()
        previousAt = 0L
    }

    private fun resetAll() {
        lockedConnectionId = if (requestedConnectionId >= 0) requestedConnectionId else -1
        resetSampling()
        lastSending = null
        lastUi = null
        lastState = null
    }
}
