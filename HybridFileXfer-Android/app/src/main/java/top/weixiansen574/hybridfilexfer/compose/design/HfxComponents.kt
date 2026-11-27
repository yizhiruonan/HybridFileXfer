package top.weixiansen574.hybridfilexfer.compose.design

import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Icon as M3Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar as M3NavigationBar
import androidx.compose.material3.NavigationBarItem as M3NavigationBarItem
import androidx.compose.material3.Scaffold as M3Scaffold
import androidx.compose.material3.Text as M3Text
import androidx.compose.material3.TopAppBar as M3TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.material3.Button as M3Button
import androidx.compose.material3.ButtonDefaults as M3ButtonDefaults
import androidx.compose.material3.Card as M3Card
import androidx.compose.material3.TextButton as M3TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.TextUnit
import androidx.compose.ui.unit.dp
import top.yukonga.miuix.kmp.basic.Button as MiuixButton
import top.yukonga.miuix.kmp.basic.ButtonDefaults as MiuixButtonDefaults
import top.yukonga.miuix.kmp.basic.Card as MiuixCard
import top.yukonga.miuix.kmp.basic.Icon as MiuixIcon
import top.yukonga.miuix.kmp.basic.NavigationBar as MiuixNavigationBar
import top.yukonga.miuix.kmp.basic.NavigationBarItem as MiuixNavigationBarItem
import top.yukonga.miuix.kmp.basic.Scaffold as MiuixScaffold
import top.yukonga.miuix.kmp.basic.Text as MiuixText
import top.yukonga.miuix.kmp.basic.TextButton as MiuixTextButton
import top.yukonga.miuix.kmp.basic.TopAppBar as MiuixTopAppBar

/*
 * 这一包是"组件门面"。
 *
 * 名字和 Miuix 的组件**一模一样**（Text / Button / Card / SwitchPreference …），
 * 界面文件只要把 import 从 top.yukonga.miuix.kmp.* 换成这里，调用处一个字都不用改：
 *   - MIUIX 分支 = 原样转发给 Miuix，参数、默认值、内部实现都没变 → 逐像素不变；
 *   - Material 3 分支 = 换成 M3 的组件和规格（胶囊按钮 / 大圆角卡片 / M3 开关）。
 *
 * 为什么不做成 when(style) 散在 282 个调用点：那样每加一个风格就要改一遍所有界面，
 * 而且"MIUIX 保持现状"这件事会变得没法一眼确认。分叉只允许出现在这个包里。
 */

/** 文本：两个分支都保持"默认颜色跟随主题"的语义（[Color.Unspecified] 交给各自的主题） */
@Composable
fun Text(
    text: String,
    modifier: Modifier = Modifier,
    color: Color = Color.Unspecified,
    fontSize: TextUnit = TextUnit.Unspecified,
    fontWeight: FontWeight? = null,
    textAlign: TextAlign? = null,
    maxLines: Int = Int.MAX_VALUE,
    overflow: TextOverflow = TextOverflow.Clip,
    softWrap: Boolean = true,
) {
    if (currentStyle() == HfxStyle.Material3) {
        M3Text(
            text = text,
            modifier = modifier,
            color = color,
            fontSize = fontSize,
            fontWeight = fontWeight,
            textAlign = textAlign,
            maxLines = maxLines,
            overflow = overflow,
            softWrap = softWrap,
        )
    } else {
        MiuixText(
            text = text,
            modifier = modifier,
            color = color,
            fontSize = fontSize,
            fontWeight = fontWeight,
            textAlign = textAlign,
            maxLines = maxLines,
            overflow = overflow,
            softWrap = softWrap,
        )
    }
}

/**
 * 按钮配色。只描述"这是哪一种按钮"（主色 / 次级 / 描边 / 纯文字），
 * 具体色值由各自风格决定 —— M3 那边要的正是这种"角色"，不是写死的颜色。
 */
class HfxButtonColors internal constructor(internal val role: Role) {
    enum class Role { Primary, Secondary, Outlined, Text }
}

/** 写法沿袭 Miuix：ButtonDefaults.buttonColorsPrimary() */
object ButtonDefaults {
    val Primary = HfxButtonColors(HfxButtonColors.Role.Primary)
    val Secondary = HfxButtonColors(HfxButtonColors.Role.Secondary)
    val Outlined = HfxButtonColors(HfxButtonColors.Role.Outlined)
    val Text = HfxButtonColors(HfxButtonColors.Role.Text)

    @Composable
    fun buttonColorsPrimary(): HfxButtonColors = Primary

    @Composable
    fun buttonColorsSecondary(): HfxButtonColors = Secondary

    @Composable
    fun buttonColorsOutlined(): HfxButtonColors = Outlined

    @Composable
    fun buttonColorsText(): HfxButtonColors = Text
}

/**
 * 主按钮。
 *
 * MIUIX：转发给 Miuix 的 Button，颜色也交给 Miuix 自己的 ButtonDefaults（现状）。
 * M3：主按钮 = 胶囊 + 主色填充；次级 = tonal（次要容器色）；描边 / 纯文字各按 M3 规格。
 * 注意 M3 的按钮高度是 40dp、水平内边距 24dp（Miuix 那边由它自己定），所以两侧
 * 文字尺寸/换行行为可能不同 —— 这也是为什么每个界面在两种风格下都要过一遍。
 */
@Composable
fun Button(
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    colors: HfxButtonColors? = null,
    content: @Composable RowScope.() -> Unit,
) {
    if (currentStyle() == HfxStyle.Material3) {
        // 没指定颜色 = "默认按钮"。Miuix 的默认按钮是灰底（次级），M3 这边就用 tonal 对上，
        // 不然弹窗里「取消」会变成和「确定」一样的实心主色
        val role = colors?.role ?: HfxButtonColors.Role.Secondary
        when (role) {
            HfxButtonColors.Role.Primary -> M3Button(
                onClick = onClick,
                modifier = modifier,
                enabled = enabled,
                colors = M3ButtonDefaults.buttonColors(
                    containerColor = HfxColors.current.actionPrimary,
                    contentColor = HfxColors.current.onActionPrimary,
                ),
                content = content,
            )
            HfxButtonColors.Role.Secondary -> M3Button(
                onClick = onClick,
                modifier = modifier,
                enabled = enabled,
                colors = M3ButtonDefaults.buttonColors(
                    containerColor = MaterialTheme.colorScheme.secondaryContainer,
                    contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                ),
                content = content,
            )
            HfxButtonColors.Role.Outlined -> androidx.compose.material3.OutlinedButton(
                onClick = onClick,
                modifier = modifier,
                enabled = enabled,
                content = content,
            )
            HfxButtonColors.Role.Text -> M3TextButton(
                onClick = onClick,
                modifier = modifier,
                enabled = enabled,
                content = content,
            )
        }
    } else if (colors == null) {
        // 关键：调用方没指定颜色时**不要**替它传 colors —— Miuix 的 Button 默认色和
        // buttonColorsPrimary() 不是一回事，替它选就等于改了 MIUIX 的现状
        MiuixButton(
            onClick = onClick,
            modifier = modifier,
            enabled = enabled,
            content = content,
        )
    } else {
        MiuixButton(
            onClick = onClick,
            modifier = modifier,
            enabled = enabled,
            colors = MiuixButtonDefaults.buttonColorsPrimary(),
            content = content,
        )
    }
}

/** 文字按钮：Miuix 收的是 text + onClick，M3 那边自己拼一个 */
@Composable
fun TextButton(
    text: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
) {
    if (currentStyle() == HfxStyle.Material3) {
        // Miuix 的 TextButton 是"灰底圆角按钮"（次级动作），对应 M3 的 FilledTonalButton；
        // 映射成 M3 的 TextButton（纯文字、无底色）会让"传输文件""关闭"这些按钮看起来像丢了按钮
        androidx.compose.material3.FilledTonalButton(onClick = onClick, modifier = modifier, enabled = enabled) {
            M3Text(text = text)
        }
    } else {
        MiuixTextButton(text = text, onClick = onClick, modifier = modifier, enabled = enabled)
    }
}

/**
 * 卡片。
 * MIUIX：Miuix 的 Card（现状）。M3：16dp 圆角 + 卡片专属底色（浅色白、深色浅一层的灰）的"色调分层"，
 * 不用阴影抬升（M3 用色阶表达层级，阴影只在浮层上用）。
 */
@Composable
fun Card(
    modifier: Modifier = Modifier,
    content: @Composable ColumnScope.() -> Unit,
) {
    if (currentStyle() == HfxStyle.Material3) {
        M3Card(
            modifier = modifier,
            shape = RoundedCornerShape(16.dp),
            colors = CardDefaults.cardColors(containerColor = HfxColors.current.cardContainer),
            elevation = CardDefaults.cardElevation(defaultElevation = 0.dp),
            content = content,
        )
    } else {
        MiuixCard(modifier = modifier, content = content)
    }
}

/**
 * 弹窗圆角。
 *
 * MIUIX 保持原来的 24dp（现状不动），M3 按规范用 28dp。
 * 做成函数（而不是常量）是因为它必须在组合期才知道当前是哪种风格。
 */
@Composable
fun hfxDialogShape(radius: Dp = 24.dp): RoundedCornerShape =
    RoundedCornerShape(if (currentStyle() == HfxStyle.Material3) 28.dp else radius)

/** 图标：Miuix 与 M3 的参数名一致，直接转发 */
@Composable
fun Icon(
    imageVector: ImageVector,
    contentDescription: String?,
    modifier: Modifier = Modifier,
    tint: Color = Color.Unspecified,
) {
    if (currentStyle() == HfxStyle.Material3) {
        M3Icon(
            imageVector = imageVector,
            contentDescription = contentDescription,
            modifier = modifier,
            tint = if (tint == Color.Unspecified) androidx.compose.material3.LocalContentColor.current else tint,
        )
    } else {
        MiuixIcon(
            imageVector = imageVector,
            contentDescription = contentDescription,
            modifier = modifier,
            tint = tint,
        )
    }
}

/** 页面骨架 */
@Composable
fun Scaffold(
    topBar: @Composable () -> Unit = {},
    bottomBar: @Composable () -> Unit = {},
    content: @Composable (PaddingValues) -> Unit,
) {
    if (currentStyle() == HfxStyle.Material3) {
        M3Scaffold(
            topBar = topBar,
            bottomBar = bottomBar,
            containerColor = MaterialTheme.colorScheme.surface,
            content = content,
        )
    } else {
        MiuixScaffold(topBar = topBar, bottomBar = bottomBar, content = content)
    }
}

/** 顶栏：Miuix 收的是 String 标题，M3 这边自己套一层 Typography */
@OptIn(androidx.compose.material3.ExperimentalMaterial3Api::class)
@Composable
fun TopAppBar(title: String) {
    if (currentStyle() == HfxStyle.Material3) {
        M3TopAppBar(
            title = { M3Text(text = title, style = MaterialTheme.typography.titleLarge) },
            colors = TopAppBarDefaults.topAppBarColors(
                containerColor = MaterialTheme.colorScheme.surface,
                titleContentColor = MaterialTheme.colorScheme.onSurface,
            ),
        )
    } else {
        MiuixTopAppBar(title = title)
    }
}

/** 底部导航栏 */
@Composable
fun NavigationBar(content: @Composable RowScope.() -> Unit) {
    if (currentStyle() == HfxStyle.Material3) {
        M3NavigationBar(
            containerColor = MaterialTheme.colorScheme.surfaceContainer,
            content = content,
        )
    } else {
        MiuixNavigationBar(content = content)
    }
}

/** 底部导航项：Miuix 收 ImageVector + String，M3 要的是两个 @Composable 槽位 */
@Composable
fun RowScope.NavigationBarItem(
    selected: Boolean,
    onClick: () -> Unit,
    icon: ImageVector,
    label: String,
) {
    if (currentStyle() == HfxStyle.Material3) {
        M3NavigationBarItem(
            selected = selected,
            onClick = onClick,
            icon = { M3Icon(imageVector = icon, contentDescription = label) },
            label = { M3Text(text = label) },
        )
    } else {
        MiuixNavigationBarItem(
            selected = selected,
            onClick = onClick,
            icon = icon,
            label = label,
        )
    }
}
