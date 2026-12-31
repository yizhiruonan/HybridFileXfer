package top.weixiansen574.hybridfilexfer.compose

import top.weixiansen574.hybridfilexfer.core.HFXLog
import top.weixiansen574.hybridfilexfer.core.pairing.PairQrCrypto
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL

/**
 * 扫码连接电脑（3.9 / 3.9.2）：手机扫电脑屏幕上的二维码，报到之后由**电脑**反向连手机的 5740。
 *
 * 为什么是这个方向：传输协议里手机始终是服务端（监听 5740），电脑是客户端。
 * 所以扫码不是让手机去连电脑，而是把「我在这儿、这是我的端口、这枚令牌对」告诉电脑，
 * 电脑再按这次 HTTP 请求的来源 IP 去连它 —— 省掉的是电脑靠 UDP 广播找手机那一步。
 *
 * h3. 3.9.2：二维码里多了一把密钥（v2）
 *
 * 3.9 的二维码只有令牌，报到之后电脑直接连上来，**没有任何身份证明** —— 局域网里任何
 * 能发 HTTP 的人都能报到，任何能连上 5740 的人都能冒充「刚扫过码的那台电脑」。
 * v2 把「凭据」和「路由」拆开：
 *
 *  * t：8 个字符的**路由令牌**，仍然走明文 HTTP（电脑靠它把这次报到对上屏幕上那枚码）；
 *    它只说明「我知道屏幕上写着什么」，谁看见屏幕都有；
 *  * k：32 字节**独立密钥**（64 个小写十六进制字符），**只存在于二维码里**。它不做任何
 *    路由，只用来在 PAIR 握手里证明「这条连接来自扫过码的那台手机」。
 *
 * 两条纪律（都是安全边界，改之前先想清楚）：
 *
 *  1. **k 绝不进 HTTP**：报到走的是明文 GET，任何中间设备（公司代理、抓包、同网段的
 *     邻居）都能读。k 一旦上了这条线就不再是秘密，整条认证立刻退化成 3.9 那套。
 *  2. **k 绝不进日志/异常/界面**：日志会被贴进 issue、发给别人。所以 QrTarget 的
 *     toString 不打印它，报错文案里也只有「这台电脑」这种级别的话。
 *
 * 另外：**不跟随重定向**。跟随 302 会把「令牌 + 端口」送到一个二维码里没写的地址上
 * （而且那台地址是 HTTP 响应里说了算的）。电脑端正常只回 200 或 4xx/5xx。
 */

/**
 * 从二维码里解出来的目标电脑。
 *
 * 刻意**不用 data class**：data class 自动生成的 toString 会把所有字段都打出来 ——
 * 包括密钥。任何一次 println(target)、任何一条日志模板，都会把它写进日志。
 */
class QrTarget internal constructor(
    /** 电脑的 IPv4 地址（二维码里写明的那个）。 */
    val host: String,
    /** 电脑的 HTTP 报到端口。 */
    val port: Int,
    /** 8 个字符的路由令牌（会走明文 HTTP，所以**不是**秘密，但也没必要打日志）。 */
    val token: String,
    secret: ByteArray,
) {
    private val secretBytes: ByteArray = secret.copyOf()

    /** 32 字节二维码密钥。每次都给一份副本：调用方改不动内部状态。 */
    val secret: ByteArray
        get() = secretBytes.copyOf()

    override fun toString(): String = "QrTarget(host=$host, port=$port)"

    override fun equals(other: Any?): Boolean =
        other is QrTarget && other.host == host && other.port == port &&
            other.token == token && other.secretBytes.contentEquals(secretBytes)

    override fun hashCode(): Int {
        var h = host.hashCode()
        h = 31 * h + port
        h = 31 * h + token.hashCode()
        h = 31 * h + secretBytes.contentHashCode()
        return h
    }
}

/** 令牌与电脑端 qr.rs 用同一套规则：8 位、去掉 0/O/1/I/l 这些容易认错的字。 */
private const val TOKEN_ALPHABET = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ"
private const val TOKEN_LEN = 8
private const val SCHEME = "hfx://pair"
/** 安全报到的路径。旧电脑端只认 /qr，它回 426 —— 见 reportToPc。 */
private const val SECURE_PATH = "/qr-v2"

/**
 * 解析 hfx://pair?h=<IP>&p=<端口>&t=<令牌>&k=<64 位小写十六进制>。
 *
 * 不是这个格式（比如随便扫到一个网址）一律返回 null —— 调用方据此提示「这不是配对码」，
 * 而不是把用户导向一个莫名其妙的地址。
 *
 * **没有 k 的旧码返回 null**（= 本地直接拒绝）：v2 的手机只有一条安全路径，没有
 * 「先试试旧协议」的回退 —— 那条回退正是这次要拆掉的东西（旧码报到之后没有任何认证，
 * 谁都能冒充那台电脑）。旧电脑端扫新码则会收到 426 并提示升级。
 */
fun parseQrPayload(text: String): QrTarget? {
    val trimmed = text.trim()
    if (!trimmed.startsWith(SCHEME)) return null
    val query = trimmed.removePrefix(SCHEME).removePrefix("?")
    if (query == trimmed) return null
    var host: String? = null
    var port = 0
    var token: String? = null
    var secretHex: String? = null
    var sawPort = false
    for (part in query.split("&")) {
        val eq = part.indexOf('=')
        if (eq <= 0) continue
        val key = part.substring(0, eq)
        val value = part.substring(eq + 1)
        when (key) {
            "h" -> host = value
            "p" -> {
                port = value.toIntOrNull() ?: return null
                sawPort = true
            }
            "t" -> token = value
            PairQrCrypto.QR_PARAM_SECRET -> secretHex = value
        }
    }
    val h = host ?: return null
    val t = token ?: return null
    val k = secretHex ?: return null
    if (!sawPort) return null
    // IPv4 四段校验：二维码内容来自外部，别把 "h=abc" 直接拼进 URL
    val octets = h.split(".")
    if (octets.size != 4) return null
    if (octets.any { it.toIntOrNull()?.let { v -> v !in 0..255 } != false }) return null
    if (port !in 1..65535) return null
    if (t.length != TOKEN_LEN || t.any { it !in TOKEN_ALPHABET }) return null
    val secret = try {
        PairQrCrypto.decodeHexSecret(k)
    } catch (e: IllegalArgumentException) {
        // 长度对但内容不是小写十六进制：这不是一枚能用的码（不是「旧码」，是坏码）
        return null
    }
    return QrTarget(h, port, t, secret)
}

/**
 * 这串内容是「3.9 时代的旧配对码」吗（有 scheme + h/p/t，但没有 k）。
 *
 * 单独判一次是为了给用户一句**可操作**的话：旧码不是「乱扫了一个网址」，而是
 * 「电脑端该升级了」。把两种情况混成一句「这不是配对码」，用户会反复对着屏幕扫。
 */
fun isLegacyPairPayload(text: String): Boolean {
    val trimmed = text.trim()
    if (!trimmed.startsWith(SCHEME)) return false
    val query = trimmed.removePrefix(SCHEME).removePrefix("?")
    if (query == trimmed) return false
    val keys = query.split("&").mapNotNull { part ->
        val eq = part.indexOf('=')
        if (eq <= 0) null else part.substring(0, eq)
    }.toSet()
    return "t" in keys && "h" in keys && PairQrCrypto.QR_PARAM_SECRET !in keys
}

internal fun pcConnectionLabel(ip: String?, channels: List<String>): String {
    if (channels.any { it.startsWith("wlan", ignoreCase = true) }) {
        return if (ip == null) "WLAN 无线" else "WLAN 无线 · $ip"
    }
    return ip ?: if (channels.any { it.startsWith("USB_ADB", ignoreCase = true) }) {
        "USB / ADB"
    } else {
        "对端地址不可用"
    }
}

/** 仅用于避免对已有 LAN 会话重复报到；地址不是配对身份凭据。 */
internal fun QrTarget.isAlreadyConnected(activePeerIps: Iterable<String?>): Boolean {
    // 扫码解析已验证 IPv4 的四段数字；和套接字返回的规范地址对齐。
    val canonicalHost = host.split('.').joinToString(".") { it.toInt().toString() }
    return activePeerIps.any { it == canonicalHost }
}

/** 报到结果：成功时 error 为空。 */
data class QrReport(val ok: Boolean, val error: String = "")

/**
 * 报到地址：http://<电脑>:<端口>/qr-v2?t=<令牌>&pp=<手机的监听端口>。
 *
 * **没有 k**，这是整个设计里最重要的一行（见文件头）。单独抽成函数是为了让用例能
 * 直接断言「URL 里没有密钥」，而不是靠读 reportToPc 的实现去确认。
 */
fun qrReportUrl(target: QrTarget, phonePort: Int): String =
    "http://${target.host}:${target.port}$SECURE_PATH?t=${target.token}&pp=$phonePort"

/**
 * 带着令牌去电脑那儿报到（**阻塞**，必须在 IO 线程调用，默认 6 秒超时）。
 *
 * 返回值只用来说清楚「为什么没成」，界面上那句提示就是它 —— 用户看不到电脑上的日志。
 *
 * 报到成功**不代表配对成功**：真正的认证在随后电脑反向连过来的那条控制连接上
 * （HFXQ + PAIR）。这里只负责让电脑知道「该去连哪台手机」。
 */
fun reportToPc(target: QrTarget, phonePort: Int, timeoutMs: Int = 6000): QrReport {
    val url = qrReportUrl(target, phonePort)
    var conn: HttpURLConnection? = null
    return try {
        conn = (URL(url).openConnection() as HttpURLConnection).apply {
            requestMethod = "GET"
            connectTimeout = timeoutMs
            readTimeout = timeoutMs
            // 不跟随重定向：302 会把令牌 + 端口送到二维码里没写的地址上，
            // 而那台地址由 HTTP 响应说了算。电脑端正常只回 200 或 4xx/5xx。
            instanceFollowRedirects = false
        }
        val code = conn.responseCode
        val body = (if (code in 200..299) conn.inputStream else conn.errorStream)
            ?.bufferedReader()?.use { it.readText() }?.trim() ?: ""
        if (code in 200..299) {
            // 走 pair()/HFXPAIR 而不是 d()：d() 在 release 包里被 BuildConfig.DEBUG 挡着，
            // 一行都不输出（HFXLog 的类注释就是这么写的）。扫码报到属于「看不见的拒绝」那一类，
            // 现场只有手机时，logcat -s HFXPAIR 就能判断到底成没成（12-05 加）。
            HFXLog.pair("QR 报到成功：" + target.host + ":" + target.port + "，等电脑连过来")
            QrReport(true)
        } else if (code in 300..399) {
            // 3xx 只可能来自「中间设备/路由器管理页」这类地方：真正的电脑端从不重定向。
            // 直接说清楚，别让用户去猜（跟随重定向是更糟的选择，见上）。
            HFXLog.pair("QR 报到被重定向（HTTP " + code + "）：拒绝跟随，请检查网络上有没有代理/门户认证")
            QrReport(false, "电脑那边回了重定向（HTTP " + code + "），为安全起见没有跟随")
        } else {
            // 电脑端把原因写在正文里（E 这枚二维码已经被用过了 / 426 请更新），直接用它
            val why = body.removePrefix("E").trim().ifEmpty { "电脑拒绝了（HTTP " + code + "）" }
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

/** 一条「扫到的内容」该怎么处理。 */
enum class QrReject {
    /** 不是 hfx://pair 链接（随便扫到一个网址）。 */
    NOT_PAIR_CODE,

    /** 是旧版配对码（没有 k）：本机不再接受，请升级电脑端。 */
    LEGACY_CODE,

    /** 从**外部**（浏览器/别的应用/系统相机）点开的链接：不在这里接受凭据。 */
    EXTERNAL_LINK,
}

/**
 * 一次扫码入口的裁决结果：要么给出目标，要么给出「为什么不行 + 该怎么做」。
 *
 * 为什么要有这一层而不是直接调 parseQrPayload：**入口本身就是安全边界**。
 * 应用内扫码器的输入来自摄像头（用户真的把镜头对准了屏幕）；外部 deep link 的输入
 * 来自任意一个应用 —— 任何人写一行 ACTION_VIEW hfx://pair?...k=... 就能激活它。
 * 把两者混在一起，等于「凭据可以被别的应用塞进来」，而用户当时什么都没做。
 * 所以裁决必须发生在 UI 拿不到 target 的那一侧（见 admitQrPayload）。
 */
class QrAdmission private constructor(
    val target: QrTarget?,
    val reject: QrReject?,
    val message: String,
) {
    val ok: Boolean
        get() = target != null

    companion object {
        fun accept(target: QrTarget) = QrAdmission(target, null, "")

        fun reject(reason: QrReject, message: String) = QrAdmission(null, reason, message)
    }
}

/**
 * 裁决一条扫到的内容。
 *
 * @param text     二维码/链接里的原文
 * @param external true = 来自外部 deep link（QrIntents 那条路）；false = 应用内扫码器
 *
 * **外部链接一律拒绝**：它可能是另一个应用发起的（没有任何用户动作），也可能是
 * 用户从浏览器点开的（页面可以伪造）。拒绝之后给的是一句能照做的话 ——
 * 「请用 App 里的扫码按钮」—— 而不是含糊的「无效」。用户想扫就再扫一次，成本很低；
 * 而接受了那条链接，就等于让别人的应用替他完成一次安全配对。
 *
 * 拒绝是**在挂授权之前**做的：一次被拒的链接不会在授权表里留下任何东西
 * （见 core.pairing.QrAuthorizationStore）。
 */
fun admitQrPayload(text: String, external: Boolean): QrAdmission {
    if (external) {
        // 先判「是不是我们的 scheme」：随便点开一个网址时不该说「请用 App 扫码」（会让人困惑），
        // 也不该走后面那条「旧码」分支（它更具体，但用户手里根本没有码）。
        if (!text.trim().startsWith(SCHEME)) {
            return QrAdmission.reject(QrReject.NOT_PAIR_CODE, "这不是配对码")
        }
        return QrAdmission.reject(
            QrReject.EXTERNAL_LINK,
            "为了安全，扫码配对只能在本应用里的「扫码连接」中完成（点开链接不算扫码）",
        )
    }
    val target = parseQrPayload(text)
    if (target != null) {
        return QrAdmission.accept(target)
    }
    if (isLegacyPairPayload(text)) {
        return QrAdmission.reject(
            QrReject.LEGACY_CODE,
            "这枚码来自旧版电脑端（没有安全凭据），请把电脑接收器升级后再出码",
        )
    }
    return QrAdmission.reject(QrReject.NOT_PAIR_CODE, "这不是配对码")
}

/**
 * 系统相机 / 浏览器里点开 hfx://pair?... 时，Activity 先把内容放这儿，界面主循环再取走处理。
 *
 * **这里只搬运、不裁决、更不挂授权**：QrConnectHandoff 只会把 ACTION_VIEW 的
 * dataString 塞进来，而那是**任何应用**都能触发的输入（BROWSABLE）。真正的裁决在
 * admitQrPayload 里，而且那条路对外部链接一律拒绝 —— 于是「别人的应用替我配对」
 * 在结构上就不成立（见那里的注释）。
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
