package top.weixiansen574.hybridfilexfer.compose

import android.content.Intent
import android.graphics.Color
import android.graphics.drawable.ColorDrawable
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.Window
import android.view.WindowManager
import android.widget.FrameLayout
import androidx.activity.OnBackPressedCallback
import androidx.appcompat.app.AppCompatActivity
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.ui.platform.ComposeView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.LifecycleRegistry
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import androidx.lifecycle.setViewTreeLifecycleOwner
import androidx.lifecycle.setViewTreeViewModelStoreOwner
import androidx.savedstate.SavedStateRegistry
import androidx.savedstate.SavedStateRegistryController
import androidx.savedstate.SavedStateRegistryOwner
import androidx.savedstate.setViewTreeSavedStateRegistryOwner
import top.weixiansen574.hybridfilexfer.Config
import top.weixiansen574.hybridfilexfer.CrashGuard
import top.weixiansen574.hybridfilexfer.ProgressWindowPolicy
import top.weixiansen574.hybridfilexfer.R
import top.weixiansen574.hybridfilexfer.ServerService
import top.weixiansen574.hybridfilexfer.compose.design.HfxDesignTheme
import top.weixiansen574.hybridfilexfer.compose.design.HfxStyle
import top.yukonga.miuix.kmp.theme.ThemeController

/**
 * 连接级传输通知点进来的**紧凑进度窗**（只有那张进度卡片，不画主界面）。
 *
 * <p>为什么单独一个 Activity + 单独任务：
 *  - 不能指向 MiuixMainActivity：那会把整个主页/传输页带到前台，用户点通知只想重新看到进度卡片；
 *  - 清单里给它独立 taskAffinity + Dialog 主题 + excludeFromRecents：启动时不会把 App 的主任务
 *    一起带到前台，卡片后面是用户原来所在的界面（桌面/别的应用），点外面/返回只关这张卡片；
 *  - singleTask：重复点通知复用同一个窗口（onNewIntent 刷新连接号/状态），不会叠出好几张卡；
 *  - 不依赖悬浮窗权限（SYSTEM_ALERT_WINDOW）：没有权限也能从通知点开；
 *  - 不读界面缓存：数据全部来自 [ConnectionProgressReader] 的服务侧真值；
 *  - 进度已结束/陈旧通知：onCreate 首次读取为 null 直接 finish，不重建空窗；传输在显示期间结束，
 *    下一个采样点立刻关窗；
 *  - 暂停/继续/取消按钮直接调 ServerService 的连接级真实控制路径，和通知按钮 r25 是同一套，
 *    状态互相反映（通知上点暂停，这里下一拍也变「已暂停」；这里取消，通知按 r25 闸门回落）。
 */
class TransferProgressActivity : AppCompatActivity() {
    companion object {
        /** 点通知时带进来的连接号（HFXServer#getId）；-1/缺省表示取当前任意活动连接 */
        const val EXTRA_CONNECTION_ID = "top.weixiansen574.hybridfilexfer.extra.PROGRESS_CONNECTION_ID"
        private const val TICK_MS = 50L
        private const val BACKGROUND_TICK_MS = 400L
        /** 从通知点过来时手指松开那一下可能以 ACTION_OUTSIDE 递进来，刚起窗的这几百毫秒内忽略 */
        private const val OUTSIDE_GRACE_MS = 600L
    }

    private val handler = Handler(Looper.getMainLooper())
    private lateinit var reader: ConnectionProgressReader
    private val snapshot = mutableStateOf<ConnectionProgress?>(null)
    private val cancelConfirm = mutableStateOf(false)
    private val themeMode = mutableStateOf(0)
    private val uiStyle = mutableStateOf(0)
    private val dynamicColor = mutableStateOf(false)
    private lateinit var owner: WindowOwner
    private var shownAt = 0L
    private var destroyed = false

    private val tick = object : Runnable {
        override fun run() {
            if (destroyed) return
            val fresh = try {
                reader.read(SystemClock.elapsedRealtime())
            } catch (_: Throwable) {
                null
            }
            if (fresh == null) {
                closeWindow()
                return
            }
            snapshot.value = fresh
            val resumed = lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)
            handler.postDelayed(this, if (resumed) TICK_MS else BACKGROUND_TICK_MS)
        }
    }

    private fun refreshNow() {
        if (destroyed) return
        val fresh = try {
            reader.read(SystemClock.elapsedRealtime())
        } catch (_: Throwable) {
            null
        }
        if (fresh == null) {
            closeWindow()
            return
        }
        snapshot.value = fresh
    }

    /**
     * 只关这张进度窗（任务照跑）；独立任务一并摘掉，不留后台空壳 Activity。
     *
     * [userDismissed] = true 表示返回键/点外面/卡片关闭等用户主动关窗：必须记入统一关闭策略，
     * 否则 onStop 把 progressWindowVisible 置回 false 后，GlobalProgress 下一拍（50ms）就会用
     * 没有遮罩、返回键也无效的系统悬浮窗把同一张卡片重新弹出来（“幽灵进度条”）。
     * 传完自动收窗（false）则只关窗，不抑制下一轮新传输。
     */
    private fun closeWindow(userDismissed: Boolean = false) {
        if (isFinishing || isDestroyed) return
        handler.removeCallbacks(tick)
        if (userDismissed) {
            ProgressWindowPolicy.dismissCurrentTransfer()
        }
        finishAndRemoveTask()
    }

    override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
        if (ev.actionMasked == MotionEvent.ACTION_OUTSIDE) {
            if (SystemClock.uptimeMillis() - shownAt < OUTSIDE_GRACE_MS) {
                return true
            }
            closeWindow(userDismissed = true)
            return true
        }
        // 兜底：某些系统/主题下 Dialog 窗口会比 wrap_content 卡片更大（或把点空白
        // 递成普通 ACTION_DOWN）。只要按下点落在卡片宿主矩形之外，同样按“点空白”
        // 关闭；卡片内的操作仍交给 Compose。
        if (ev.actionMasked == MotionEvent.ACTION_DOWN) {
            val host = findViewById<View>(R.id.progress_panel_host)
            val loc = IntArray(2)
            host.getLocationOnScreen(loc)
            val x = ev.rawX
            val y = ev.rawY
            val outside = x < loc[0] || x >= loc[0] + host.width ||
                y < loc[1] || y >= loc[1] + host.height
            if (outside) {
                if (SystemClock.uptimeMillis() - shownAt >= OUTSIDE_GRACE_MS) {
                    closeWindow(userDismissed = true)
                }
                return true
            }
        }
        return super.dispatchTouchEvent(ev)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        cancelConfirm.value = false
        shownAt = SystemClock.uptimeMillis()
        // 用户再次点通知是显式要求重新显示进度窗：清除上一轮关闭抑制。
        ProgressWindowPolicy.reopen()
        val requested = intent.getIntExtra(EXTRA_CONNECTION_ID, -1)
        if (requested != reader.requestedConnectionId) {
            reader = ConnectionProgressReader(requested)
        }
        refreshNow()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // AppCompat Dialog 主题：必须在 super.onCreate 之后、setContentView 之前关掉窗口标题
        supportRequestWindowFeature(Window.FEATURE_NO_TITLE)
        CrashGuard.install()
        supportActionBar?.hide()

        val requested = intent.getIntExtra(EXTRA_CONNECTION_ID, -1)
        reader = ConnectionProgressReader(requested)
        // 进度已经结束 / 陈旧通知：直接收尾，绝不凭空造一个空进度窗
        val initial = try {
            reader.read(SystemClock.elapsedRealtime())
        } catch (_: Throwable) {
            null
        }
        if (initial == null) {
            finish()
            return
        }
        snapshot.value = initial
        val cfg = Config.getInstance(applicationContext)
        themeMode.value = cfg.themeMode
        uiStyle.value = cfg.uiStyle
        dynamicColor.value = cfg.dynamicColor

        setContentView(R.layout.activity_transfer_progress)
        // 和 ShareActivity 同一套窗口口径：WRAP_CONTENT + 透明背景 + 窗口 dim；屏幕里只看得到卡片
        window.setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
        window.setDimAmount(0.35f)
        // 点卡片外的压暗区要由系统递一条 ACTION_OUTSIDE 进来：FLAG_WATCH_OUTSIDE_TOUCH
        // 必须配合 FLAG_NOT_TOUCH_MODAL（见 WindowManager.LayoutParams 文档）；
        // r28 以前把 NOT_TOUCH_MODAL clear 掉，系统不会把窗外触摸交给我们，表现就是
        // “点空白地方关不掉”。窗口本身仍是 wrap_content 的卡片大小。
        window.addFlags(WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL)
        window.addFlags(WindowManager.LayoutParams.FLAG_WATCH_OUTSIDE_TOUCH)
        window.setLayout(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT)
        setFinishOnTouchOutside(false)
        dropStrayWindowTitle()

        owner = WindowOwner().also { it.start() }
        val compose = ComposeView(this).apply {
            setViewTreeLifecycleOwner(owner)
            setViewTreeViewModelStoreOwner(owner)
            setViewTreeSavedStateRegistryOwner(owner)
            setContent {
                val mode = themeMode.value
                val controller = remember(mode) {
                    ThemeController(colorSchemeMode = HfxTheme.colorSchemeModeOf(mode))
                }
                HfxDesignTheme(
                    style = if (uiStyle.value == 1) HfxStyle.Material3 else HfxStyle.Miuix,
                    dark = HfxTheme.isDark(applicationContext, mode),
                    controller = controller,
                    dynamicColor = dynamicColor.value && uiStyle.value == 1,
                ) {
                    val current = snapshot.value
                    if (current != null) {
                        ReceiveProgressPanel(
                            state = current.state,
                            onDismiss = { closeWindow(userDismissed = true) },
                            sending = current.sending,
                            onPause = { ServerService.pauseTransfer(current.connectionId) },
                            onResume = { ServerService.resumeTransfer(current.connectionId) },
                            onCancel = { cancelConfirm.value = true },
                            bare = true,
                        )
                        if (cancelConfirm.value) {
                            CancelTransferDialog(
                                sending = current.sending,
                                onKeep = {
                                    cancelConfirm.value = false
                                    ServerService.cancelTransferFromNotification(current.connectionId, false)
                                    refreshNow()
                                },
                                onDiscard = {
                                    cancelConfirm.value = false
                                    ServerService.cancelTransferFromNotification(current.connectionId, true)
                                    refreshNow()
                                },
                                onDismiss = { cancelConfirm.value = false },
                            )
                        }
                    }
                }
            }
        }
        // 必须显式给 ComposeView WRAP_CONTENT：FrameLayout.addView(child) 默认生成的
        // LayoutParams 是 MATCH_PARENT，会把 wrap_content 的根容器撑到整屏宽，空白处
        // 就变成窗口内部点击而不是 ACTION_OUTSIDE，同样会关不掉。
        findViewById<FrameLayout>(R.id.progress_panel_host).addView(
            compose,
            FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ),
        )
        shownAt = SystemClock.uptimeMillis()

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                closeWindow(userDismissed = true)
            }
        })
    }

    /** 兜底：某些 AppCompat 版本在 Dialog 系主题下会往窗口里插一颗标题 TextView，别让它挤在卡片上 */
    private fun dropStrayWindowTitle() {
        try {
            title = ""
            val id = resources.getIdentifier("title", "id", packageName)
            if (id == 0) return
            val titleView = window.decorView.findViewById<View>(id) ?: return
            val parent = titleView.parent
            val host = findViewById<View>(R.id.progress_panel_host)
            if (parent is ViewGroup && parent !== host) {
                parent.removeView(titleView)
            }
        } catch (_: Throwable) {
        }
    }

    override fun onStart() {
        super.onStart()
        // 用户明确点通知/重新看到紧凑窗：清除关闭抑制（若首次读取已无进度并 finish，则不算打开）。
        if (!isFinishing && !isDestroyed) {
            ProgressWindowPolicy.reopen()
        }
        // 我这张卡片就是“进度浮窗”：显示期间别让后台的全局悬浮窗再叠一张一样的
        ServerService.progressWindowVisible = true
        GlobalTransferOverlay.hide()
    }

    override fun onResume() {
        super.onResume()
        ServerService.progressWindowVisible = true
        GlobalTransferOverlay.hide()
        refreshNow()
        if (!isFinishing && !isDestroyed) {
            ProgressWindowPolicy.reopen()
            startTicker()
        }
    }

    override fun onStop() {
        super.onStop()
        // 退到后台/关闭后恢复原规则：全局悬浮窗下一拍按真实状态决定去留
        ServerService.progressWindowVisible = false
    }

    override fun onDestroy() {
        destroyed = true
        handler.removeCallbacks(tick)
        if (::owner.isInitialized) {
            try {
                owner.stop()
            } catch (_: Throwable) {
            }
        }
        ServerService.progressWindowVisible = false
        super.onDestroy()
    }

    private fun startTicker() {
        handler.removeCallbacks(tick)
        handler.post(tick)
    }

    /** 手动给 ComposeView 挂齐三个 owner（同 GlobalTransferOverlay / SharePanel 的 Owner 做法） */
    private class WindowOwner : LifecycleOwner, ViewModelStoreOwner, SavedStateRegistryOwner {
        private val registry = LifecycleRegistry(this)
        private val store = ViewModelStore()
        private val savedState = SavedStateRegistryController.create(this)
        override val lifecycle: Lifecycle get() = registry
        override val viewModelStore: ViewModelStore get() = store
        override val savedStateRegistry: SavedStateRegistry get() = savedState.savedStateRegistry

        init {
            try {
                savedState.performAttach()
            } catch (e: Throwable) {
                android.util.Log.w("HFXProgressWindow", "owner attach failed", e)
            }
        }

        fun start() {
            try {
                savedState.performRestore(null)
                registry.currentState = Lifecycle.State.CREATED
                registry.currentState = Lifecycle.State.RESUMED
            } catch (e: Throwable) {
                android.util.Log.w("HFXProgressWindow", "owner start failed", e)
            }
        }

        fun stop() {
            try {
                registry.currentState = Lifecycle.State.DESTROYED
                store.clear()
            } catch (_: Throwable) {
            }
        }
    }
}
