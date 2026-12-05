package top.weixiansen574.hybridfilexfer.compose.design

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider as M3Divider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Slider as M3Slider
import androidx.compose.material3.Switch as M3Switch
import androidx.compose.material3.Text as M3Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.dp
import top.yukonga.miuix.kmp.preference.ArrowPreference as MiuixArrowPreference
import top.yukonga.miuix.kmp.preference.OverlayDropdownPreference as MiuixDropdownPreference
import top.yukonga.miuix.kmp.preference.SliderPreference as MiuixSliderPreference
import top.yukonga.miuix.kmp.preference.SwitchPreference as MiuixSwitchPreference

/*
 * 设置项（一行一条的那种）。
 *
 * 这几个组件 Miuix 和 M3 的差别最大：Miuix 的行有它自己的一套内边距、字号、右侧控件尺寸，
 * M3 没有"设置行"这种组件，只能按 Material You 的规矩自己拼（每行 56dp 高、标题 16sp、
 * 摘要 13sp、右侧控件用 M3 的 Switch / 右箭头）。
 *
 * MIUIX 分支依旧是原样转发 —— 设置页是用户升级后最容易一眼看出变化的地方，这里不能有任何闪失。
 */

/**
 * M3 的设置行骨架：标题 + 摘要 + 右侧控件。
 * 48dp 的最小高度、水平 16dp、垂直 8dp：M3 列表项的常规密度，行高在两种风格下都不会挤。
 */
@Composable
private fun M3PreferenceRow(
    title: String,
    summary: String,
    onClick: (() -> Unit)? = null,
    trailing: @Composable (RowScope.() -> Unit)? = null,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .then(if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier)
            .padding(horizontal = 16.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(modifier = Modifier.weight(1f)) {
            M3Text(
                text = title,
                style = MaterialTheme.typography.bodyLarge,
                color = MaterialTheme.colorScheme.onSurface,
            )
            if (summary.isNotEmpty()) {
                Spacer(Modifier.width(2.dp))
                M3Text(
                    text = summary,
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        if (trailing != null) {
            Spacer(Modifier.width(12.dp))
            trailing()
        }
    }
    M3Divider(
        modifier = Modifier.padding(start = 16.dp, end = 16.dp),
        color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = 0.5f),
    )
}

/** 开关行 */
@Composable
fun SwitchPreference(
    title: String,
    summary: String = "",
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
    enabled: Boolean = true,
) {
    if (currentStyle() == HfxStyle.Material3) {
        M3PreferenceRow(
            title = title,
            summary = summary,
            onClick = if (enabled) ({ onCheckedChange(!checked) }) else null,
        ) {
            M3Switch(
                checked = checked,
                onCheckedChange = onCheckedChange,
                enabled = enabled,
            )
        }
    } else {
        MiuixSwitchPreference(
            title = title,
            summary = summary,
            checked = checked,
            onCheckedChange = onCheckedChange,
            enabled = enabled,
        )
    }
}

/** 点了就进下一层 / 弹个框的行（右侧是"当前值 + >"） */
@Composable
fun ArrowPreference(
    title: String,
    summary: String = "",
    onClick: () -> Unit,
    endActions: @Composable RowScope.() -> Unit = {},
) {
    if (currentStyle() == HfxStyle.Material3) {
        M3PreferenceRow(title = title, summary = summary, onClick = onClick) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                endActions()
                Spacer(Modifier.width(4.dp))
                M3Text(
                    text = ">",
                    style = MaterialTheme.typography.titleMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    } else {
        MiuixArrowPreference(
            title = title,
            summary = summary,
            onClick = onClick,
            endActions = endActions,
        )
    }
}

/**
 * 下拉选择行。
 * MIUIX：Miuix 的 OverlayDropdownPreference（现状）。
 * M3：行右侧显示当前项，点开是 M3 的 DropdownMenu —— 顺带说明一下，M3 规范里下拉选择
 * 应该用 ExposedDropdownMenu，但这里是"设置行整行可点"，用 Dock 在行上的 DropdownMenu
 * 更贴合原布局；菜单项本身仍是标准 M3 菜单项。
 */
@Composable
fun OverlayDropdownPreference(
    title: String,
    summary: String = "",
    items: List<String>,
    selectedIndex: Int,
    onSelectedIndexChange: (Int) -> Unit,
) {
    if (currentStyle() == HfxStyle.Material3) {
        var expanded by remember { mutableStateOf(false) }
        M3PreferenceRow(
            title = title,
            summary = summary,
            onClick = { expanded = true },
        ) {
            // 菜单必须锚在「右侧那个当前值」上，不能锚在整行上。
            //
            // DropdownMenu 是相对**放置它的那个父布局的左上角**摆的：原来它和整行塞在同一个
            // Box 里，父布局 = 整行（这一行宽 2000 多 px），于是菜单永远贴着整行左边缘弹出来，
            // 也就是用户 2026-11-28 报的「切到 Material 3 之后那个切换菜单跑到左边去了」。
            // 实测（Pad 2136px 宽）：M3 菜单项文字左边 x=77（整行左边 88），Miuix 那边是
            // 右侧浮层、卡片右边缘贴着行尾 x≈2036。MIUIX 分支走 Miuix 的 OverlayDropdownPreference
            // 自带定位，所以只有 M3 有这个毛病。
            Box {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    M3Text(
                        text = items.getOrElse(selectedIndex) { "" },
                        style = MaterialTheme.typography.bodyLarge,
                        color = MaterialTheme.colorScheme.primary,
                    )
                    Spacer(Modifier.width(4.dp))
                    M3Text(
                        text = "⌄",
                        style = MaterialTheme.typography.titleMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                DropdownMenu(expanded = expanded, onDismissRequest = { expanded = false }) {
                    items.forEachIndexed { index, item ->
                        DropdownMenuItem(
                            text = {
                                M3Text(
                                    text = item,
                                    color = if (index == selectedIndex) {
                                        MaterialTheme.colorScheme.primary
                                    } else {
                                        MaterialTheme.colorScheme.onSurface
                                    },
                                )
                            },
                            onClick = {
                                expanded = false
                                onSelectedIndexChange(index)
                            },
                        )
                    }
                }
            }
        }
    } else {
        MiuixDropdownPreference(
            title = title,
            summary = summary,
            items = items,
            selectedIndex = selectedIndex,
            onSelectedIndexChange = onSelectedIndexChange,
        )
    }
}

/**
 * 带滑块的设置行（现在用于「界面缩放」）。
 *
 * 参数列表是照 Miuix 的 SliderPreference 抄的：这一行在 MIUIX 下必须**一模一样**
 * （它带磁吸关键点、拖动时整页禁止翻页这些交互），所以 MIUIX 分支原样转发，
 * keyPoints / magnetThreshold 这些只有 Miuix 认识的参数也一并传下去。
 * M3 分支用 M3 的 Slider 重画：M3 没有"磁吸关键点"这种交互，也不需要 valueText 以外的装饰。
 */
@Composable
fun SliderPreference(
    title: String,
    summary: String = "",
    value: Float,
    onValueChange: (Float) -> Unit,
    modifier: Modifier = Modifier,
    valueText: String? = null,
    valueRange: ClosedFloatingPointRange<Float> = 0f..1f,
    steps: Int = 0,
    keyPoints: List<Float>? = null,
    showKeyPoints: Boolean = false,
    magnetThreshold: Float = 0f,
    onValueChangeFinished: (() -> Unit)? = null,
    onClick: (() -> Unit)? = null,
    enabled: Boolean = true,
) {
    if (currentStyle() == HfxStyle.Material3) {
        Column(modifier = modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Column(modifier = Modifier.weight(1f)) {
                    M3Text(
                        text = title,
                        style = MaterialTheme.typography.bodyLarge,
                        color = MaterialTheme.colorScheme.onSurface,
                    )
                    if (summary.isNotEmpty()) {
                        M3Text(
                            text = summary,
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
                if (valueText != null) {
                    M3Text(
                        text = valueText,
                        style = MaterialTheme.typography.labelLarge,
                        color = MaterialTheme.colorScheme.primary,
                        modifier = Modifier
                            .then(if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier)
                            .padding(start = 12.dp),
                    )
                }
            }
            M3Slider(
                value = value,
                onValueChange = onValueChange,
                valueRange = valueRange,
                steps = steps,
                enabled = enabled,
                onValueChangeFinished = onValueChangeFinished,
            )
        }
    } else {
        MiuixSliderPreference(
            title = title,
            summary = summary,
            value = value,
            onValueChange = onValueChange,
            modifier = modifier,
            valueText = valueText,
            valueRange = valueRange,
            steps = steps,
            keyPoints = keyPoints,
            showKeyPoints = showKeyPoints,
            magnetThreshold = magnetThreshold,
            onValueChangeFinished = onValueChangeFinished,
            onClick = onClick,
            enabled = enabled,
        )
    }
}
