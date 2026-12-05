package top.weixiansen574.hybridfilexfer.compose.design

import kotlin.math.pow

/**
 * 按钮配色的真实色值（ARGB）。
 *
 * <p>放在纯 Kotlin 文件里（不 import Compose）有两个原因：
 * - [HfxStyle] 里 M3 那套色板直接引用这些常量，界面上用的就是这里测的值，不存在"测试抄一份副本"；
 * - 单测可以直接算对比度，把"深色/浅色下看不看得清"变成断言，而不是靠人眼。
 *
 * <p>MIUIX 风格不走这里：按钮颜色由 Miuix 自己的 ButtonDefaults 决定（保持改造前原样）。
 */
object HfxButtonTokens {
    /** 主按钮底色：品牌蓝（浅色 / 深色两套，深色压暗一点，白字仍 > 4.5:1） */
    const val PRIMARY_LIGHT: Long = 0xFF2F6BF6
    const val PRIMARY_DARK: Long = 0xFF3B6BF5
    /** 主按钮文字：两种主题都是白字（见 HfxStyle 里 onActionPrimary 的注释） */
    const val ON_PRIMARY: Long = 0xFFFFFFFF

    /** 次级按钮：M3 的 tonal（次要容器色 + 对应文字色） */
    const val SECONDARY_LIGHT: Long = 0xFFDFE1F9
    const val ON_SECONDARY_LIGHT: Long = 0xFF171A2C
    const val SECONDARY_DARK: Long = 0xFF424659
    const val ON_SECONDARY_DARK: Long = 0xFFDFE1F9

    /** WCAG 2.x 相对亮度 */
    fun relativeLuminance(argb: Long): Double {
        fun channel(value: Int): Double {
            val s = value / 255.0
            return if (s <= 0.03928) s / 12.92 else ((s + 0.055) / 1.055).pow(2.4)
        }
        val r = channel(((argb shr 16) and 0xFF).toInt())
        val g = channel(((argb shr 8) and 0xFF).toInt())
        val b = channel((argb and 0xFF).toInt())
        return 0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    /** 前景/背景对比度（1.0 ~ 21.0）；正文级可读性门槛 4.5 */
    fun contrastRatio(foreground: Long, background: Long): Double {
        val a = relativeLuminance(foreground)
        val b = relativeLuminance(background)
        return (maxOf(a, b) + 0.05) / (minOf(a, b) + 0.05)
    }
}
