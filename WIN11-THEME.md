# Win11 原生配色 + 动效（给 PC 端 Slint 用）

> 数据来源：`microsoft-ui-xaml` 仓库 `controls/dev/CommonStyles/Common_themeresources_any.xaml`（2026-12-01 抓取，55,804 字节）。
> 表里凡是「合成后」的值，都是把带 alpha 的 WinUI 颜色**按 Win11 的叠放顺序合成到不透明底色上**算出来的 —— Slint 的色值不带混合，必须自己算。

## 一、底色与卡片

| 令牌 | 浅色（原始） | 深色（原始） | 浅色合成后 | 深色合成后 | 用途 |
|---|---|---|---|---|---|
| SolidBackgroundFillColorBase | #F3F3F3 | #202020 | **#F3F3F3** | **#202020** | 窗口底 |
| SolidBackgroundFillColorSecondary | #EEEEEE | #1C1C1C | **#EEEEEE** | **#1C1C1C** | 侧栏/次级区域 |
| SolidBackgroundFillColorTertiary | #F9F9F9 | #282828 | **#F9F9F9** | **#282828** | 分组内衬 |
| SolidBackgroundFillColorQuarternary | #FFFFFF | #2C2C2C | **#FFFFFF** | **#2C2C2C** | 输入框/弹出层 |
| CardBackgroundFillColorDefault | #B3FFFFFF | #0DFFFFFF | **#FBFBFB** | **#2B2B2B** | 卡片（70% 白 / 5% 白） |
| CardStrokeColorDefault | #0F000000 | #19000000 | **#ECECEC** | **#262626** | 卡片描边 |
| ControlStrokeColorDefault | #0F000000 | #12FFFFFF | **#E4E4E4** | **#3A3A3A** | 输入框描边 |
| ControlFillColorDefault | #B3FFFFFF | #0FFFFFFF | **#FBFBFB** | **#2E2E2E** | 控件底 |

**合成算式**（以卡片为例）：
```
浅色： 0.7*255 + 0.3*243 = 251.4 → #FB   （#B3FFFFFF 是 70% 白，底 #F3F3F3）
深色： 0.0508*255 + 0.9492*32 = 43.3 → #2B（#0DFFFFFF 是 5% 白，底 #202020）
```

## 二、文字

| 令牌 | 浅色原始 | 深色原始 | 浅色合成后 | 深色合成后 |
|---|---|---|---|---|
| TextFillColorPrimary | #E4000000 | #FFFFFF | **#1A1A1A** | **#FFFFFF** |
| TextFillColorSecondary | #9E000000 | #C5FFFFFF | **#5F5F5F** | **#CFCFCF** |
| TextFillColorTertiary | #72000000 | #87FFFFFF | **#8A8A8A** | **#9B9B9B** |
| TextFillColorDisabled | #5C000000 | #5DFFFFFF | **#A7A7A7** | **#7E7E7E** |

## 三、强调色

WinUI 里 `AccentFillColorDefault = SystemAccentColorLight2` —— **跟着系统走**。
「使用系统强调色」这个开关必须真的读系统强调色；关掉时用固定的 Windows 默认蓝 `#0078D4`（浅）/ `#4CC2FF`（深）。

## 四、动效（WinUI / Fluent 2 的量级）

| 场景 | 时长 | 曲线 | 属性 |
|---|---|---|---|
| 标签页切换（下划线） | 200 ms | decelerate `cubic-bezier(0,0,0,1)` | 下划线 `x` / `width` |
| 标签页切换（内容） | 150 ms | decelerate | 内容 `opacity` 0→1（**不做横向滑动**，Win11 设置页是淡入） |
| 展开/收起（更多设置、分组） | 200 ms | decelerate | 容器 `height`、箭头 `rotation-angle` 150 ms |
| 下拉框展开 | 150 ms | decelerate | 弹出层 `opacity` + `scale` 0.98→1.0 |
| 悬停（按钮/行） | 100 ms | linear | 背景色 |

**Slint 写法**（`ui/app.slint`）：
```
Rectangle {
    animate x, width { duration: 200ms; easing: cubic-bezier(0, 0, 0, 1); }
}

// 展开/收起：别 animate height 之外的东西，否则文字会先动后长
VerticalLayout {
    animate height { duration: 200ms; easing: cubic-bezier(0, 0, 0, 1); }
}
```

**红线**：`min-width` / `min-height` 是初始窗口尺寸，别拿去当动画目标（我们被这条咬过一次，窗口锁死在 286）。

## 五、验收

- **取像素**，不许“看着像”：卡片底色、窗口底色、正文色、次要文字色、卡片描边，各给 RGB，和上表比；
- 浅色深色**各一张**截图；
- 动效：**录屏或连续截图**证明中间帧存在（只给首尾两张等于没证明），至少给出动效时长内的 3 个中间时刻的截图或 `x` 值。

## 六、这条约定要写进代码注释

`HfxTheme` 里每个色值旁标注对应的 WinUI 令牌名（如 `// CardBackgroundFillColorDefault`），
否则半年后没人知道 `#FBFBFB` 是哪来的，改主题时会当成随意值删掉。
