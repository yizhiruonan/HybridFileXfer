package top.weixiansen574.hybridfilexfer.compose

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

import top.weixiansen574.hybridfilexfer.core.pairing.QrAuthorizationStore

/**
 * 扫码报到的解析与裁决用例（3.9.2）。
 *
 * 守的是三件"看代码看不出来、出事才发现"的事：
 *
 *  1. **密钥不进 HTTP**：报到 URL 里只有令牌和端口。这一条是整条认证的地基 ——
 *     报到走明文 GET，k 一旦上这条线就不再是秘密。
 *  2. **旧码（没有 k）本地拒绝**：没有"先试试旧协议"的回退，回退正是这次拆掉的东西。
 *  3. **外部 deep link 一律拒绝**：链接是任何应用都能发的 intent，接受它就等于让别人
 *     替用户完成一次安全配对；只有应用内扫码器（摄像头）才算"用户动作"。
 *
 * 不需要真机、不需要网络：这里只碰纯函数（解析 / 拼 URL / 裁决）。
 */
class QrConnectTest {

    private val secretHex =
        "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"

    private fun fullCode(
        host: String = "192.168.3.20",
        port: Int = 8080,
        token: String = "A2B3C4D5",
        k: String = secretHex,
    ) = "hfx://pair?h=" + host + "&p=" + port + "&t=" + token + "&k=" + k

    private fun legacyCode() = "hfx://pair?h=192.168.3.20&p=8080&t=A2B3C4D5"

    // ------------------------------------------------------------------
    // 解析
    // ------------------------------------------------------------------

    @Test
    fun parsesCompletePayload() {
        val target = parseQrPayload(fullCode())
        assertTrue(target != null)
        target!!
        assertEquals("192.168.3.20", target.host)
        assertEquals(8080, target.port)
        assertEquals("A2B3C4D5", target.token)
        assertEquals(32, target.secret.size)
        assertEquals(0x00, target.secret[0].toInt() and 0xff)
        assertEquals(0xff, target.secret[31].toInt() and 0xff)
    }

    @Test
    fun wirelessChannelsAreNeverShownAsUsbAdb() {
        assertEquals("WLAN 无线 · 192.168.3.54", pcConnectionLabel("192.168.3.54", listOf("wlan0")))
        assertEquals("WLAN 无线", pcConnectionLabel(null, listOf("USB_ADB", "wlan0#2")))
        assertEquals("USB / ADB", pcConnectionLabel(null, listOf("USB_ADB#2")))
        assertEquals("对端地址不可用", pcConnectionLabel(null, listOf("eth0")))
    }

    @Test
    fun detectsOnlyAnActiveConnectionToTheScannedPc() {
        val target = parseQrPayload(fullCode(host = "192.168.3.020"))!!
        assertTrue(target.isAlreadyConnected(listOf(null, "192.168.3.21", "192.168.3.20")))
        assertFalse(target.isAlreadyConnected(listOf(null, "192.168.3.21")))
        assertFalse(target.isAlreadyConnected(emptyList()))
    }

    /** 参数顺序不该影响解析（电脑端拼串的顺序是它的实现细节）。 */
    @Test
    fun parsesRegardlessOfParameterOrder() {
        val target = parseQrPayload("hfx://pair?k=" + secretHex + "&t=A2B3C4D5&p=8080&h=192.168.3.20")
        assertTrue(target != null)
        assertEquals("192.168.3.20", target!!.host)
    }

    /** 前后空白（有些扫码器会带换行）不算错。 */
    @Test
    fun trimsSurroundingWhitespace() {
        assertTrue(parseQrPayload("\n  " + fullCode() + "  \n") != null)
    }

    /**
     * 没有 k 的旧码：**本地直接拒绝**。
     *
     * 单独断言这一条，是因为"能解析出来但只是没有密钥"最容易被写成"按旧协议继续"。
     */
    @Test
    fun legacyPayloadWithoutSecretIsRejectedLocally() {
        assertNull("旧码（没有 k）竟然还能解析", parseQrPayload(legacyCode()))
        assertTrue("旧码应该被单独认出来（好给用户一句可操作的话）", isLegacyPairPayload(legacyCode()))
    }

    @Test
    fun badPayloadsAreRejected() {
        val bad = listOf(
            "",
            "hello",
            "https://example.com/?h=1.2.3.4&p=80&t=AAAAAAAA&k=" + secretHex,
            "hfx://pair",
            "hfx://pair?h=192.168.3.20&p=8080&t=A2B3C4D5&k=",
            "hfx://pair?h=192.168.3.20&p=8080&t=A2B3C4D5&k=" + secretHex.uppercase(),
            "hfx://pair?h=192.168.3.20&p=8080&t=A2B3C4D5&k=" + secretHex.dropLast(2),
            "hfx://pair?h=192.168.3&p=8080&t=A2B3C4D5&k=" + secretHex,
            "hfx://pair?h=192.168.3.999&p=8080&t=A2B3C4D5&k=" + secretHex,
            "hfx://pair?h=192.168.3.20&p=0&t=A2B3C4D5&k=" + secretHex,
            "hfx://pair?h=192.168.3.20&p=70000&t=A2B3C4D5&k=" + secretHex,
            "hfx://pair?h=192.168.3.20&t=A2B3C4D5&k=" + secretHex,
            "hfx://pair?h=192.168.3.20&p=8080&t=A2B3C4&k=" + secretHex,
            "hfx://pair?h=192.168.3.20&p=8080&t=A2B3C4O&k=" + secretHex,
            "hfx://pair?h=192.168.3.20&p=8080&k=" + secretHex,
        )
        for (text in bad) {
            assertNull("这份内容不该被当成配对码：" + text, parseQrPayload(text))
        }
    }

    // ------------------------------------------------------------------
    // 报到 URL：密钥绝不上线
    // ------------------------------------------------------------------

    @Test
    fun reportUrlCarriesTokenAndPortButNeverSecret() {
        val target = parseQrPayload(fullCode())!!
        val url = qrReportUrl(target, 5740)
        assertEquals("http://192.168.3.20:8080/qr-v2?t=A2B3C4D5&pp=5740", url)
        assertTrue("报到地址不是 /qr-v2", url.contains("/qr-v2"))
        assertFalse("密钥竟然进了 HTTP URL", url.contains(secretHex))
        assertFalse("URL 里出现了 k 参数", url.contains("k="))
    }

    /** 取密钥的前 8 个十六进制字符：如果它出现在 URL 里就说明拼进去了。 */
    @Test
    fun reportUrlNeverEmbedsSecretEvenFragment() {
        val target = parseQrPayload(fullCode())!!
        val url = qrReportUrl(target, 5740)
        val prefix = secretHex.substring(0, 8)
        assertFalse("URL 里出现了密钥前缀 " + prefix, url.contains(prefix))
    }

    // ------------------------------------------------------------------
    // toString / 日志卫生
    // ------------------------------------------------------------------

    /** QrTarget.toString 不许打印密钥（它会出现在日志模板、崩溃报告里）。 */
    @Test
    fun targetToStringNeverLeaksSecret() {
        val target = parseQrPayload(fullCode())!!
        val text = target.toString()
        assertFalse("toString 里出现了密钥", text.contains(secretHex))
        assertFalse(text.contains(secretHex.substring(0, 16)))
        assertTrue(text.contains("192.168.3.20"))
    }

    /** secret 是副本：调用方改不动内部状态。 */
    @Test
    fun secretIsDefensivelyCopied() {
        val target = parseQrPayload(fullCode())!!
        val leaked = target.secret
        leaked.fill(0)
        assertEquals(0x00, target.secret[0].toInt() and 0xff)
        assertEquals(0xff, target.secret[31].toInt() and 0xff)
        assertFalse("两次读到的 secret 是同一个数组", target.secret === target.secret)
    }

    // ------------------------------------------------------------------
    // 入口裁决
    // ------------------------------------------------------------------

    /** 应用内扫码器（摄像头）：接受。 */
    @Test
    fun inAppScannerAccepts() {
        val admission = admitQrPayload(fullCode(), external = false)
        assertTrue(admission.ok)
        assertEquals("192.168.3.20", admission.target!!.host)
        assertNull(admission.reject)
        assertEquals("", admission.message)
    }

    /**
     * 外部 deep link：**一律拒绝**，并提示用应用内扫码。
     *
     * 这条是 BROWSABLE intent 的防线：任何应用都能发 ACTION_VIEW 的 hfx://pair 链接，
     * 用户当时什么都没做。接受它等于让别人的应用替用户完成一次安全配对。
     */
    @Test
    fun externalDeepLinkIsRejectedWithActionableMessage() {
        val admission = admitQrPayload(fullCode(), external = true)
        assertFalse("外部链接竟然被接受了", admission.ok)
        assertNull(admission.target)
        assertEquals(QrReject.EXTERNAL_LINK, admission.reject)
        assertTrue("提示里应该说清楚「去应用里扫」", admission.message.contains("扫码"))
        assertFalse(admission.message.contains(secretHex))
        assertFalse(admission.message.contains("A2B3C4D5"))
        assertTrue("外部链接确实是个配对码形状（证明拒绝发生在裁决而不是解析）",
            parseQrPayload(fullCode()) != null)
    }

    /** 外部链接里根本不是配对码（比如随便一个网址）：说「这不是配对码」，不提扫码。 */
    @Test
    fun externalNonPairLinkSaysNotAPairCode() {
        val admission = admitQrPayload("https://example.com/hello", external = true)
        assertEquals(QrReject.NOT_PAIR_CODE, admission.reject)
        assertEquals("这不是配对码", admission.message)
    }

    /** 应用内扫到旧码：给一句能照做的提示（升级电脑端），而不是含糊的「无效」。 */
    @Test
    fun inAppLegacyCodeTellsUserToUpgrade() {
        val admission = admitQrPayload(legacyCode(), external = false)
        assertEquals(QrReject.LEGACY_CODE, admission.reject)
        assertTrue("提示应该让人去升级电脑端", admission.message.contains("升级"))
    }

    /** 应用内扫到别的东西：不是配对码。 */
    @Test
    fun inAppNoiseSaysNotAPairCode() {
        for (text in listOf("https://example.com", "随便一段文字", "WIFI:S:home;")) {
            val admission = admitQrPayload(text, external = false)
            assertEquals(QrReject.NOT_PAIR_CODE, admission.reject)
            assertEquals("这不是配对码", admission.message)
        }
    }

    /** 裁决在挂授权之前完成：被拒的输入不会在授权表里留下任何东西。 */
    @Test
    fun rejectedPayloadNeverStagesAuthorization() {
        val store = QrAuthorizationStore.get()
        store.resetForTest()
        try {
            admitQrPayload(fullCode(), external = true)
            admitQrPayload(legacyCode(), external = false)
            admitQrPayload("hello", external = false)
            assertNull("被拒的扫码竟然留下了一枚授权", store.peek())
            assertFalse(store.hasLiveGrant(System.currentTimeMillis()))
        } finally {
            store.resetForTest()
        }
    }

    /** intent 侧只搬运 pair 链接，别的 scheme 一概不理。 */
    @Test
    fun intentHandoffAcceptsOnlyPairScheme() {
        assertEquals(fullCode(), QrIntents.takeIfPairingLink("  " + fullCode() + "  "))
        assertNull(QrIntents.takeIfPairingLink("https://example.com"))
        assertNull(QrIntents.takeIfPairingLink(null))
        assertNull(QrIntents.takeIfPairingLink("   "))
    }
}
