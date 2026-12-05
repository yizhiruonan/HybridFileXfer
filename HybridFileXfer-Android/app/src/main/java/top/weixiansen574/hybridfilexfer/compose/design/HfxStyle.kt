package top.weixiansen574.hybridfilexfer.compose.design

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import android.os.Build
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.platform.LocalContext
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.ReadOnlyComposable
import androidx.compose.runtime.movableContentOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import top.yukonga.miuix.kmp.theme.MiuixTheme
import top.yukonga.miuix.kmp.theme.ThemeController

/**
 * 界面风格。**只影响"长什么样"**，不影响明暗（明暗还是 HfxTheme 那三档）。
 *
 * - [Miuix]：3.1.0 到 3.7 一直在用的 MIUI 风格。所有组件在这里都是**直接转发**给 Miuix 的实现，
 *   一个参数都不改 —— 这样"升级后老用户看不出变化"是结构上成立的，不靠人眼比对。
 * - [Material3]：Material You。实现全在 design 包里，Miuix 那边一行不改。
 */
enum class HfxStyle(val label: String) {
    Miuix("MIUIX"),
    Material3("Material 3"),
}

/** 当前风格。给组件内部用；界面代码不该 when(style) 到处分叉，分叉只发生在 design 包里 */
val LocalHfxStyle = staticCompositionLocalOf { HfxStyle.Miuix }

/** 别处判风格用这个，省得每处都 import LocalHfxStyle */
@Composable
@ReadOnlyComposable
internal fun currentStyle(): HfxStyle = LocalHfxStyle.current

/**
 * 语义色板：只收 UI 里**真正用到**的角色（全项目就这 8 个），
 * 这样两个风格各给一套映射就够了，不用把整套 Miuix 色板和 M3 色板一一对应。
 */
@Immutable
class HfxColorScheme(
    val primary: Color,
    /**
     * 实心主按钮的底色 / 按钮文字色。
     *
     * 为什么不直接用 primary + onPrimary：M3 深色规范里的 primary 是**浅色调**（浅蓝），
     * 必须配深色字才好看；而本应用所有主按钮的文案都写死了白字（14 处），
     * 硬按规范就会得到"白字压浅蓝"这种几乎看不见的按钮。
     * 所以按钮单独用一个品牌蓝（浅深两套都够深的蓝），正文强调色才用 M3 的 primary。
     */
    val actionPrimary: Color,
    val onActionPrimary: Color,
    /** 卡片底色：M3 里卡片必须和页面"同色系但不同明度"，深色下要比页面**更浅**一层（这是 M3 的层级表达） */
    val cardContainer: Color,
    val surface: Color,
    val surfaceContainer: Color,
    val surfaceVariant: Color,
    val onSurface: Color,
    val secondaryContainerVariant: Color,
    val onSurfaceVariantSummary: Color,
    val onSurfaceVariantActions: Color,
)

/** 写法刻意和 [MiuixTheme.colorScheme] 一样：MiuixTheme.colorScheme.x → HfxColors.current.x */
object HfxColors {
    val current: HfxColorScheme
        @Composable
        @ReadOnlyComposable
        get() = LocalHfxColors.current
}

val LocalHfxColors = staticCompositionLocalOf<HfxColorScheme> {
    error("HfxColors 没被提供：界面要包在 HfxDesignTheme 里")
}

/** MIUIX 分支：全部取 Miuix 自己的值，一个色值都不改 —— 这是"老用户看不出变化"的底**
 */
@Composable
private fun miuixColors(): HfxColorScheme {
    val c = MiuixTheme.colorScheme
    return HfxColorScheme(
        primary = c.primary,
        // MIUIX 分支不用这三个角色（按钮和卡片都走 Miuix 自己的实现），给等价的值，别留未初始化的字段
        actionPrimary = c.primary,
        onActionPrimary = Color.White,
        cardContainer = c.surface,
        surface = c.surface,
        surfaceContainer = c.surfaceContainer,
        surfaceVariant = c.surfaceVariant,
        onSurface = c.onSurface,
        secondaryContainerVariant = c.secondaryContainerVariant,
        onSurfaceVariantSummary = c.onSurfaceVariantSummary,
        onSurfaceVariantActions = c.onSurfaceVariantActions,
    )
}

/**
 * Material 3 的两套配色（浅 / 深）。
 *
 * **没有做动态取色（Monet）**：色值固定，这样同一台机器上截图、拍摄、对比都稳定。
 * 主色沿用应用一直以来的蓝（#2F7CF6 一族），换风格时用户不会觉得"变了个 App"。
 */
// 主按钮的品牌蓝（浅色/深色两套）。深色下压暗一点，白字对比度仍然 > 4.5:1。
// 色值放在 HfxButtonTokens 里，单测直接算对比度（见 BoostDialogUiTest）
private val ACTION_BLUE_LIGHT = Color(HfxButtonTokens.PRIMARY_LIGHT)
private val ACTION_BLUE_DARK = Color(HfxButtonTokens.PRIMARY_DARK)

private val M3LightColors = lightColorScheme(
    primary = Color(0xFF2F6BF6),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFFDCE1FF),
    onPrimaryContainer = Color(0xFF00164F),
    secondary = Color(0xFF5A5D72),
    onSecondary = Color(0xFFFFFFFF),
    secondaryContainer = Color(HfxButtonTokens.SECONDARY_LIGHT),
    onSecondaryContainer = Color(HfxButtonTokens.ON_SECONDARY_LIGHT),
    tertiary = Color(0xFF2F6BF6),
    background = Color(0xFFFBF8FD),
    onBackground = Color(0xFF1B1B1F),
    surface = Color(0xFFFBF8FD),
    onSurface = Color(0xFF1B1B1F),
    surfaceVariant = Color(0xFFE2E1EC),
    onSurfaceVariant = Color(0xFF45464F),
    surfaceContainerLowest = Color(0xFFFFFFFF),
    surfaceContainerLow = Color(0xFFF5F2F7),
    surfaceContainer = Color(0xFFEFEDF1),
    surfaceContainerHigh = Color(0xFFE9E7EC),
    surfaceContainerHighest = Color(0xFFE4E1E6),
    outline = Color(0xFF757780),
    outlineVariant = Color(0xFFC5C5D0),
    error = Color(0xFFBA1A1A),
    onError = Color(0xFFFFFFFF),
)

private val M3DarkColors = darkColorScheme(
    primary = Color(0xFFB3C5FF),
    onPrimary = Color(0xFF002661),
    primaryContainer = Color(0xFF1B3E94),
    onPrimaryContainer = Color(0xFFDCE1FF),
    secondary = Color(0xFFC3C5DD),
    onSecondary = Color(0xFF2C2F42),
    secondaryContainer = Color(HfxButtonTokens.SECONDARY_DARK),
    onSecondaryContainer = Color(HfxButtonTokens.ON_SECONDARY_DARK),
    tertiary = Color(0xFFB3C5FF),
    background = Color(0xFF131316),
    onBackground = Color(0xFFE4E1E6),
    surface = Color(0xFF131316),
    onSurface = Color(0xFFE4E1E6),
    surfaceVariant = Color(0xFF45464F),
    onSurfaceVariant = Color(0xFFC6C5D0),
    surfaceContainerLowest = Color(0xFF0D0D10),
    surfaceContainerLow = Color(0xFF1B1B1F),
    surfaceContainer = Color(0xFF1F1F23),
    surfaceContainerHigh = Color(0xFF2A2A2E),
    surfaceContainerHighest = Color(0xFF353539),
    outline = Color(0xFF8F9099),
    outlineVariant = Color(0xFF45464F),
    error = Color(0xFFFFB4AB),
    onError = Color(0xFF690005),
)

/**
 * Material 3 分支的语义色：从 M3 的色板里挑对应的角色。
 *
 * 卡片底色按明暗分开取：浅色下用最浅的一层（白），深色下用比页面浅一层的 surfaceContainer。
 * 这不是随便调色，是 M3 表达层级的规矩 —— 深色里卡片比页面更暗，就分不出"卡片浮在页面上"了。
 */
@Composable
private fun material3Colors(dark: Boolean): HfxColorScheme {
    val c = MaterialTheme.colorScheme
    return HfxColorScheme(
        primary = c.primary,
        actionPrimary = if (dark) ACTION_BLUE_DARK else ACTION_BLUE_LIGHT,
        onActionPrimary = Color.White,
        // 和正文里那 13 处显式用的 surfaceContainer 保持同一个值 —— 不然首页是灰卡、设置页是白卡
        cardContainer = c.surfaceContainer,
        surface = c.surface,
        surfaceContainer = c.surfaceContainer,
        surfaceVariant = c.surfaceVariant,
        onSurface = c.onSurface,
        secondaryContainerVariant = c.secondaryContainer,
        onSurfaceVariantSummary = c.onSurfaceVariant,
        onSurfaceVariantActions = c.onSurfaceVariant,
    )
}

/**
 * 全应用（含悬浮窗、分享面板）唯一的主题入口。
 *
 * 只做三件事：给当前风格、给对应的色板、MIUIX 时再把 MiuixTheme 装上。
 * 界面代码全部走 design 包里的同名组件，所以这里换成哪一种风格，下面整棵树就跟着换。
 */
@Composable
fun HfxDesignTheme(
    style: HfxStyle,
    dark: Boolean,
    controller: ThemeController,
    // 动态取色（Material You）。只在 M3 风格下有意义，MIUIX 分支不看这个值 ——
    // MIUIX 要逐像素保持现状，连一个字符的色差都不能有。
    dynamicColor: Boolean = false,
    // 每次从后台回到前台 +1：用来把"重新读一次系统取色"变成一次真正的重组。
    // 系统换壁纸不会发通知给应用，所以这只能做到"回前台时更新"（见交付说明的限制）。
    dynamicEpoch: Int = 0,
    content: @Composable () -> Unit,
) {
    // 动态取色只有 Android 12（API 31）起才有系统接口。
    // 26~30 上不伪造一套取色：设置项那边会显示成"Android 12 起支持"，这里直接走固定色板。
    val canDynamic = dynamicColor && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S
    val context = LocalContext.current
    val m3Scheme = remember(dark, canDynamic, dynamicEpoch) {
        when {
            canDynamic -> if (dark) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
            dark -> M3DarkColors
            else -> M3LightColors
        }
    }
    // 关键：把界面包成"可移动内容"再交给两种风格的外壳。
    //
    // 为什么必须这样：MaterialTheme 和 MiuixTheme 是两个不同的组合函数，直接 if/else 包
    // 的话，界面在组合树里的位置一换，它内部的 remember（当前在第几个页签、哪个弹窗开着）
    // 就跟着旧子树一起被丢掉 —— 用户切一下风格，界面"啪"地回到主页。
    // movableContentOf 就是给这种"整块内容换个父亲"的场景用的：位置变了，状态跟着走。
    val movable = remember { movableContentOf(content) }
    if (style == HfxStyle.Material3) {
        MaterialTheme(
            colorScheme = m3Scheme,
            typography = Typography(),
        ) {
            CompositionLocalProvider(
                LocalHfxStyle provides HfxStyle.Material3,
                LocalHfxColors provides material3Colors(dark),
                content = movable,
            )
        }
    } else {
        // MIUIX：完全交给 MiuixTheme，和改造前一致
        MiuixTheme(controller = controller) {
            CompositionLocalProvider(
                LocalHfxStyle provides HfxStyle.Miuix,
                LocalHfxColors provides miuixColors(),
                content = movable,
            )
        }
    }
}
