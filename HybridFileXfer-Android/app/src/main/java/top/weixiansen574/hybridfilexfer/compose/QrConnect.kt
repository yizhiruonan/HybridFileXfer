package top.weixiansen574.hybridfilexfer.compose

import top.weixiansen574.hybridfilexfer.core.HFXLog
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL

/**
 * 扫码连接电脑（3.9）：手机扫电脑屏幕上的二维码，报到之后由**电脑**反向连手机的 5740。
 *
 * 为什么是这个方向：传输协议里手机始终是服务端（监听 5740），电脑是客户端。
 * 所以扫码不是让手机去连电脑，而是把「我在这儿、这是我的端口、这枚令牌对」告诉电脑，
 * 电脑再按这次 HTTP 请求的来源 IP 去连它 —— 省掉的是电脑靠 UDP 广播找手机那一步。
 */

/** 从二维码里解出来的目标电脑。 */
data class QrTarget(val host: String, val port: Int, val token: String)

/** 令牌与电脑端 qr.rs 用同一套规则：8 位、去掉 0/O/1/I/l 这些容易认错的字。 */
private const val TOKEN_ALPHABET = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ"
private const val TOKEN_LEN = 8
private const val SCHEME = "hfx://pair"

/**
 * 解析 `hfx://pair?h=<IP>&p=<端口>&t=<令牌>`。
 *
 * 不是这个格式（比如随便扫到一个网址）一律返回 null —— 调用方据此提示「这不是配对码」，
 * 而不是把用户导向一个莫名其妙的地址。
 */
fun parseQrPayload(text: String): QrTarget? {
    val trimmed = text.trim()
    if (!trimmed.startsWith(SCHEME)) return null
    val query = trimmed.removePrefix(SCHEME).removePrefix("?")
    if (query == trimmed) return null
    var host: String? = null
    var port = 0
    var token: String? = null
    for (part in query.split("&")) {
        val eq = part.indexOf('=')
        if (eq <= 0) continue
        val key = part.substring(0, eq)
        val value = part.substring(eq + 1)
        when (key) {
            "h" -> host = value
            "p" -> port = value.toIntOrNull() ?: return null
            "t" -> token = value
        }
    }
    val h = host ?: return null
    val t = token ?: return null
    // IPv4 四段校验：二维码内容来自外部，别把 "h=abc" 直接拼进 URL
    val octets = h.split(".")
    if (octets.size != 4) return null
    if (octets.any { it.toIntOrNull()?.let { v -> v !in 0..255 } != false }) return null
    if (port !in 1..65535) return null
    if (t.length != TOKEN_LEN || t.any { it !in TOKEN_ALPHABET }) return null
    return QrTarget(h, port, t)
}

/** 报到结果：成功时 [error] 为空。 */
data class QrReport(val ok: Boolean, val error: String = "")

/**
 * 带着令牌去电脑那儿报到：`GET http://<电脑>:<端口>/qr?t=<令牌>&pp=<手机的监听端口>`。
 *
 * **阻塞**函数，必须在 IO 线程调用（5 秒超时）。返回值只用来说清楚"为什么没成"，
 * 界面上那句提示就是它 —— 用户看不到电脑上的日志。
 */
fun reportToPc(target: QrTarget, phonePort: Int, timeoutMs: Int = 6000): QrReport {
    val url = "http://${target.host}:${target.port}/qr?t=${target.token}&pp=$phonePort"
    var conn: HttpURLConnection? = null
    return try {
        conn = (URL(url).openConnection() as HttpURLConnection).apply {
            requestMethod = "GET"
            connectTimeout = timeoutMs
            readTimeout = timeoutMs
        }
        val code = conn.responseCode
        val body = (if (code in 200..299) conn.inputStream else conn.errorStream)
            ?.bufferedReader()?.use { it.readText() }?.trim() ?: ""
        if (code in 200..299) {
            // 走 pair()/HFXPAIR 而不是 d()：d() 在 release 包里被 BuildConfig.DEBUG 挡着，
            // 一行都不输出（HFXLog 的类注释就是这么写的）。扫码报到属于"看不见的拒绝"那一类，
            // 现场只有手机时，logcat -s HFXPAIR 就能判断到底成没成（12-05 加）。
            HFXLog.pair("QR 报到成功：" + target.host + ":" + target.port + "，等电脑连过来")
            QrReport(true)
        } else {
            // 电脑端把原因写在正文里（E\t这枚二维码已经被用过了），直接用它
            val why = body.removePrefix("E").trim().ifEmpty { "电脑拒绝了（HTTP $code）" }
            HFXLog.pair("QR 报到失败（HTTP " + code + "）：" + why)
            QrReport(false, why)
        }
    } catch (e: IOException) {
        HFXLog.pair("QR 报到失败：连不上 " + target.host + ":" + target.port + "（" + e.message + "）")
        QrReport(false, "连不上电脑（" + (e.message ?: "网络错误") + "）")
    } finally {
        conn?.disconnect()
    }
}

/**
 * 系统相机 / 浏览器里点开 `hfx://pair?...` 时，Activity 先把内容放这儿，界面主循环再取走处理。
 *
 * 为什么要有这条路：用户完全可以用**系统相机**扫电脑上的码（很多人习惯这样），
 * 那时 App 是被 deep link 唤起来的，走的不是应用内扫码器。两条路最终都汇到
 * [parseQrPayload] + [reportToPc]，所以行为一致 —— 也让我们可以用 adb 直接验这条路。
 */
object QrIntents {
    @Volatile
    var pending: String? = null

    fun takeIfPairingLink(raw: String?): String? {
        val text = raw?.trim() ?: return null
        return if (text.startsWith("hfx://pair")) text else null
    }
}

/** Activity 侧的一行封装：从 intent 里认出配对链接，交给界面。 */
object QrConnectHandoff {
    fun capture(intent: android.content.Intent?) {
        if (intent == null) return
        if (intent.action != android.content.Intent.ACTION_VIEW) return
        QrIntents.takeIfPairingLink(intent.dataString)?.let { QrIntents.pending = it }
    }
}
