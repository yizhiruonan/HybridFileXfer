//! “取消接收 / 取消发送”确认框：纯 CPUI 视图，只绘制并报告用户意图。
//!
//! 本文件是 `ui/app.slint` 最新快照里 `CancelAskWindow`（424x172 逻辑像素）的 CPUI 版本：
//! 背景 `HfxTheme.dlg-bg`，接收方向沿用 `CancelAskWindow` 快照文案；发送方向使用
//! CPUI 专用的 PC 发件语义文案（只请求手机处理，不删除 PC 源文件、不保证保留或已删除），
//! 按钮样式与交互复刻
//! `NativeButton`（26 高、外圈 1px、外圆角 5 / 内填充圆角 4、12px 常规字、悬停填充、
//! 默认按钮的 `HfxTheme.dlg-focus` 焦点环）。所有颜色由调用方通过 [`CancelTheme`] 传入，
//! 视图不读系统设置、不读全局主题，也不把浅色写死。
//!
//! # 宿主契约（安全边界）
//!
//! * **视图只返回意图，不执行任何动作。** 它不会取消传输、不会删除本机或手机上的文件、
//!   不会碰设备/网络/定时器，也不保存“已提交”标记。`show` 每帧只画界面并报告本帧输入。
//! * **Continue**：用户选择此刻不取消（点了“继续接收/继续发送”、按了 Escape，或宿主把
//!   标题栏关闭映射成 Continue）。它不表示传输成功或已送达。
//! * **KeepProgress**：用户选择保留半截数据/续传记录（默认按钮）。它只是一种意图，
//!   不表示数据已经落盘、已经保留成功，更不表示已经送达。
//! * **DiscardPartial**：用户选择“不保留，删掉”。它只是一种意图，不表示文件已经被删除；
//!   发送方向指的是手机上的那份，由宿主后续通过协议让它删，视图不负责也不可能确认删除完成。
//! * **Escape** 始终返回 `Some(Choice::Continue)`，并且优先于同一帧里完成的按钮单击或
//!   Enter/Space 激活。
//! * **标题栏关闭不是 CPUI 视图事件。** 宿主必须把本窗口的关闭请求（例如 CPUI 的关闭
//!   请求/`App` 层事件）映射为 [`closing_choice()`]（即 `Choice::Continue`），与 Slint 里的
//!   `dismiss()` 一致；它和 Esc 一样表示“继续/不取消”，不是 KeepProgress 或 DiscardPartial。
//! * **鼠标/触控**只认三颗按钮之一上真正完成的单击：按下并在同一颗按钮上释放后的那一帧
//!   才返回对应 `Choice`。只有按下没有释放、按住多帧、拖到别处再释放、右键、点在空白处
//!   都不返回。
//! * **键盘**：打开时默认焦点是 `KeepProgress`（保留进度），所以盲按 Enter（或 Space）
//!   得到的是安全的 `Some(Choice::KeepProgress)`，绝不会把 `DiscardPartial` 当作盲回车
//!   默认值。Tab / Shift+Tab 按视觉顺序在三颗按钮间移动焦点；只有用户明确把焦点移到别的
//!   按钮后，Enter/Space 才会激活那颗按钮。焦点只是 `Ui` 内部的临时界面状态（`Ui::local_mut`），
//!   不参与返回值之外的任何状态。CPUI 0.4 的按键模型是逐帧的按键事件（`Input::keys`），
//!   没有 key-up 状态，因此 Enter 在按键事件到达的那一帧激活当前焦点按钮，和 CPUI 内置
//!   `Button` 一致；指针按住未释放的判定见上一条。
//! * **收到 `Some` 之后**：宿主先关闭/移除本视图，再把该意图只提交一次给传输控制层。
//!   视图没有“已提交”闩锁：没有新输入的帧返回 `None`，不会重复报告旧事件；但若宿主收到
//!   `Some` 后不关窗，下一次用户再完成一次单击/激活会再次返回 `Some`——那是新的用户动作。
//!   “只提交一次”的幂等性由宿主在首次 `Some` 后立即关窗并加一次性闸门保证。
//!
//! # 给宿主的尺寸与标题
//!
//! 宿主把本视图放进 [`WINDOW_WIDTH`] x [`WINDOW_HEIGHT`] 逻辑像素的窗口；`show` 会像旧
//! 实现一样调用 `ui.set_title` 设置标题（接收“取消接收”、发送“取消发送”）。标题栏的
//! 配色/绘制/关闭按钮仍由 CPUI 宿主负责，不在本视图内；收到本窗口的关闭请求时，宿主用
//! `closing_choice()` 得到要提交的 `Choice::Continue`（先关窗，再按同一套一次性闸门处理）。

use cpui::accesskit::Role;
use cpui::{Align, Color, Key, Response, Style, Ui, Widget};

/// `CancelAskWindow` 的窗口宽度（逻辑像素，最新 `ui/app.slint`：`width: 424px`）。
pub const WINDOW_WIDTH: f32 = 424.0;
/// `CancelAskWindow` 的窗口高度（逻辑像素，最新 `ui/app.slint`：`height: 172px`）。
pub const WINDOW_HEIGHT: f32 = 172.0;

/// 标题栏/窗口关闭按钮的显式契约：宿主把本窗口的关闭请求映射为这个选择。
///
/// 恒为 [`Choice::Continue`]（继续当前传输、不取消），与 Slint `CancelAskWindow` 的
/// `dismiss()` 以及 `show` 对 Escape 的处理一致；**不是** `KeepProgress`，更不是
/// `DiscardPartial`。它是 `const fn`，可直接用于宿主关闭事件的匹配或常量初始化。
///
/// 这只给出用户界面意图：调用它本身不关窗、不修改任何状态；宿主仍须先关闭本视图，再把它
/// 交给与 `show` 返回值相同的一次性提交路径。它也不表示传输已送达或已保留任何数据。
///
/// ```text
/// // 宿主关闭事件处理器（示意）：
/// // on_close_requested => close_dialog(); submit_once(closing_choice());
/// ```
pub const fn closing_choice() -> Choice {
    Choice::Continue
}

/// 确认框是哪一个方向的取消。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// 接收方向：半截文件在电脑上。对应 Slint `root.sending == false`。
    Receive,
    /// 发送方向：半截数据在手机上。对应 Slint `root.sending == true`。
    Send,
}

/// 用户在确认框里表达的一种意图；视图本身不执行它。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Choice {
    /// 继续原来的传输（点“继续接收/继续发送”、Escape，或宿主把标题栏关闭映射到这里）。
    Continue,
    /// 保留进度（默认按钮与默认焦点）：接收方向是电脑留半截文件/续传记录；发送方向
    /// 只是请手机尽量保留已收部分/续传记录以便续传，不保证手机一定保留，也不表示已送达。
    /// PC 源文件在任何方向、任何选择下都不会被删除。
    KeepProgress,
    /// 不保留，删掉：接收方向由电脑收尾删除半截文件；发送方向只是请求手机删除本轮
    /// 已接收文件及续传记录（可能含已写完文件），手机未确认前不代表已删除，且从不删除
    /// PC 源文件。仅表示用户意图，不表示已送达。
    DiscardPartial,
}

impl Choice {
    /// 默认按钮、默认键盘焦点：保留进度（最保守、不会丢半截数据的那颗）。
    pub const DEFAULT: Choice = Choice::KeepProgress;
}

/// 渲染确认框所需的全部颜色与明暗标记，由宿主从解析后的 `HfxTheme` 填入。
///
/// 每个字段的文档注明它对应 `ui/app.slint` 的哪个 `HfxTheme` 令牌；[`CancelTheme::light`]
/// 与 [`CancelTheme::dark`] 给出最新基准的默认值，但字段全是公开的，宿主可以传入自己的
/// 解析结果（例如系统强调色/高对比度方案）。视图只读取这些字段，不访问系统全局状态。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CancelTheme {
    /// 宿主解析出的明暗状态（对应 `HfxTheme.dark`）。只作信息标记，颜色以各字段为准。
    pub dark: bool,
    /// 对话框主体背景，对应 `HfxTheme.dlg-bg`（浅 `#F0F0F0` / 深 `#202020`）。
    pub dialog_background: Color,
    /// 问句正文与按钮文字，对应 `HfxTheme.dlg-text`（浅 `#000000` / 深 `#FFFFFF`）。
    pub text: Color,
    /// 问句下方的正文说明，对应 `HfxTheme.text-2`（浅 `#5F5F5F` / 深 `#CFCFCF`）。
    pub secondary_text: Color,
    /// 关于“保留/不保留”的提示行，对应 `HfxTheme.text-3`（浅 `#8A8A8A` / 深 `#9B9B9B`）。
    pub tertiary_text: Color,
    /// 按钮常态填充，对应 `HfxTheme.dlg-btn-fill`（浅 `#FDFDFD` / 深 `#2B2B2B`）。
    pub button_fill: Color,
    /// 按钮悬停填充，对应 `HfxTheme.dlg-btn-fill-hover`（浅 `#F5F5F5` / 深 `#323232`）。
    pub button_fill_hover: Color,
    /// 非焦点按钮外圈描边，对应 `HfxTheme.dlg-btn-border`（浅 `#D0D0D0` / 深 `#3A3A3A`）。
    pub button_border: Color,
    /// 获得焦点/默认的按钮外圈，对应 `HfxTheme.dlg-focus`（浅 `#0078D4` / 深 `#4CC2FF`）。
    pub focus_border: Color,
}

impl CancelTheme {
    /// 最新 `HfxTheme` 的浅色解析值（`dark == false`）。
    pub fn light() -> Self {
        Self {
            dark: false,
            dialog_background: Color::hex(0xF0F0F0),
            text: Color::hex(0x000000),
            secondary_text: Color::hex(0x5F5F5F),
            tertiary_text: Color::hex(0x8A8A8A),
            button_fill: Color::hex(0xFDFDFD),
            button_fill_hover: Color::hex(0xF5F5F5),
            button_border: Color::hex(0xD0D0D0),
            focus_border: Color::hex(0x0078D4),
        }
    }

    /// 最新 `HfxTheme` 的深色解析值（`dark == true`）。
    pub fn dark() -> Self {
        Self {
            dark: true,
            dialog_background: Color::hex(0x202020),
            text: Color::hex(0xFFFFFF),
            secondary_text: Color::hex(0xCFCFCF),
            tertiary_text: Color::hex(0x9B9B9B),
            button_fill: Color::hex(0x2B2B2B),
            button_fill_hover: Color::hex(0x323232),
            button_border: Color::hex(0x3A3A3A),
            focus_border: Color::hex(0x4CC2FF),
        }
    }

    /// 按宿主解析出的 `HfxTheme.dark` 选默认浅/深色值。
    pub fn from_dark(dark: bool) -> Self {
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }
}

impl Default for CancelTheme {
    /// 与 [`CancelTheme::light`] 相同，便于测试/预览；生产宿主应显式传入解析后的主题。
    fn default() -> Self {
        Self::light()
    }
}

/// 当前方向上的全部可见文案。接收方向与 `CancelAskWindow` 快照逐字一致；发送方向为
/// CPUI 专用的 PC 发件方准确语义，不再沿用手机作发件方或接收本机删除的旧措辞。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CopyText {
    title: &'static str,
    question: &'static str,
    body: &'static str,
    hint: &'static str,
    continue_label: &'static str,
}

const DISCARD_LABEL: &str = "不保留，删掉";
const KEEP_LABEL: &str = "保留进度";

fn copy_for(direction: Direction) -> CopyText {
    match direction {
        Direction::Receive => CopyText {
            title: "取消接收",
            question: "取消接收？",
            body: "已经收到的部分怎么处理？（选好之后就停，这几秒传输先照常跑）",
            hint: "保留进度：留半截文件和续传记录，下次接着传；不保留：删掉。",
            continue_label: "继续接收",
        },
        Direction::Send => CopyText {
            title: "取消发送",
            question: "取消发送？",
            body: "电脑上的源文件无论怎么选都不会删除；选择后会请求中断发送。",
            hint: "保留进度：仅请手机尽量保留已收部分/续传记录以便续传，不保证保留；不保留：仅请求手机删除本轮已接收文件与续传记录（可能含已写完文件），手机未确认前不代表已删除。",
            continue_label: "继续发送",
        },
    }
}

// 布局基准（最新 ui/app.slint CancelAskWindow 481-535 + NativeButton 289-333）。
const DIALOG_PADDING: i32 = 16;
const DIALOG_SPACING: i32 = 8;
const TEXT_SIZE: i32 = 12;
// Slint 12px 文本的行盒；旧 CPUI 对照实测 CPUI 默认 12px 行高是 16，这里压到 14 才与基准一致。
const TEXT_LINE_HEIGHT: i32 = 14;
// 发送方向的正文在 Slint 里占两行（第二行只有“跑)”）；旧对照实测 388 是最窄的匹配宽度。
const BODY_WIDTH: f32 = 388.0;
const ACTION_ROW_HEIGHT: f32 = 26.0;
const CONTINUE_WIDTH: f32 = 92.0;
const DISCARD_WIDTH: f32 = 128.0;
const KEEP_WIDTH: f32 = 104.0;
// NativeButton：外圈圆角 5，1px 描边；CPUI 的不透明填充 + 实线描边会先铺外圈颜色，
// 再以内缩 1px、圆角 5-1=4 填底色，正好等于 Slint 的 body 内层。
const BUTTON_RADIUS: f32 = 5.0;
const BUTTON_BORDER: f32 = 1.0;

/// 键盘焦点在三颗按钮间按视觉顺序（左到右）循环。
fn cycle_focus(current: Choice, backwards: bool) -> Choice {
    match (current, backwards) {
        (Choice::Continue, false) => Choice::DiscardPartial,
        (Choice::DiscardPartial, false) => Choice::KeepProgress,
        (Choice::KeepProgress, false) => Choice::Continue,
        (Choice::Continue, true) => Choice::KeepProgress,
        (Choice::DiscardPartial, true) => Choice::Continue,
        (Choice::KeepProgress, true) => Choice::DiscardPartial,
    }
}

/// 绘制“取消接收/取消发送”确认框，并返回本帧用户表达的意图。
///
/// * `ui`：CPUI 当前帧的 Ui；宿主把窗口设为 [`WINDOW_WIDTH`] x [`WINDOW_HEIGHT`] 逻辑像素。
/// * `direction`：接收或发送方向，决定标题/问句/正文/提示/继续按钮文案。
/// * `theme`：宿主解析好的颜色集合（通常 `CancelTheme::from_dark(hfx_dark)` 或逐字段传入）。
///
/// 返回 `None` 表示这一帧用户还没有做出选择（包括刚打开、仅悬停、仅按下未释放、
/// 拖出按钮后释放、右键、单纯按 Tab 等）。返回 `Some(choice)` 只表示用户意图，
/// 视图不执行也不确认任何传输/删除动作。
///
/// 安全语义：Escape 总是 `Some(Choice::Continue)` 并优先于同帧的按钮单击或 Enter/Space；
/// 默认焦点/默认按钮是 `Choice::KeepProgress`，盲按 Enter/Space 只会得到它，绝不会是
/// `DiscardPartial`。宿主在本函数首次返回 `Some` 后必须先关窗、再只提交一次；视图没有
/// 内部“已提交”状态，不能替代宿主的关窗与幂等闸门。标题栏关闭由宿主映射 `Continue`。
/// 详见模块级文档。
pub fn show(ui: &mut Ui<'_>, direction: Direction, theme: &CancelTheme) -> Option<Choice> {
    let text = copy_for(direction);
    // 标题在标题栏：接收“取消接收”，发送“取消发送”。
    ui.set_title(text.title);

    // 键盘焦点：每帧读取 Tab/Shift+Tab，只把它存成 Ui 局部的临时界面状态；默认 Keep。
    // 注意：先读输入再进入 local_mut 闭包，避免同时可变借用 ui。
    let tab = ui.key_pressed(Key::Tab);
    let backwards = ui.input().shift;
    let focus = ui.local_mut(
        FOCUS_KEY,
        || Choice::DEFAULT,
        |focused| {
            if tab {
                *focused = cycle_focus(*focused, backwards);
            }
            *focused
        },
    );

    let mut clicked: Option<Choice> = None;

    // 根 Rectangle：100% x 100%、width 424 / height 172 的窗口由宿主提供；主体 dlg-bg，
    // border-width: 0（边框/标题栏由 DWM/宿主负责）。VerticalLayout padding 16、spacing 8。
    ui.container(
        Style::column()
            .fill()
            .p(DIALOG_PADDING)
            .gap(DIALOG_SPACING)
            .bg(theme.dialog_background),
    )
    .children(|ui| {
        // 正文问句：12px 常规、dlg-text、不换行（Slint Text 默认 no-wrap，短句单行）。
        ui.text(text.question)
            .text_size(TEXT_SIZE)
            .line_height(TEXT_LINE_HEIGHT)
            .font_normal()
            .text_color(theme.text)
            .w_fill();

        // 问句下的说明：12px 常规、text-2、word-wrap。388 宽让发送方向按基准换成两行。
        ui.text(text.body)
            .text_size(TEXT_SIZE)
            .line_height(TEXT_LINE_HEIGHT)
            .font_normal()
            .text_color(theme.secondary_text)
            .w(BODY_WIDTH);

        // 保留/不保留提示：12px 常规、text-3、在布局宽度内 word-wrap。
        ui.text(text.hint)
            .text_size(TEXT_SIZE)
            .line_height(TEXT_LINE_HEIGHT)
            .font_normal()
            .text_color(theme.tertiary_text)
            .w_fill();

        // Rectangle { vertical-stretch: 1; }：把按钮行压到底部内边距上方。
        ui.spacer();

        // HorizontalLayout { height: 26px; spacing: 8px; ... }：前导弹性空白让三颗按钮右对齐。
        ui.container(
            Style::row()
                .w_fill()
                .h(ACTION_ROW_HEIGHT)
                .gap(DIALOG_SPACING),
        )
        .children(|ui| {
            ui.spacer();
            if native_button(
                ui,
                text.continue_label,
                CONTINUE_WIDTH,
                focus == Choice::Continue,
                theme,
            ) {
                clicked = Some(Choice::Continue);
            }
            if native_button(
                ui,
                DISCARD_LABEL,
                DISCARD_WIDTH,
                focus == Choice::DiscardPartial,
                theme,
            ) {
                clicked = Some(Choice::DiscardPartial);
            }
            if native_button(
                ui,
                KEEP_LABEL,
                KEEP_WIDTH,
                focus == Choice::KeepProgress,
                theme,
            ) {
                clicked = Some(Choice::KeepProgress);
            }
        });
    });

    // 返回优先级：Escape 永远 Continue 且压过同帧的单击/键盘激活；否则已完成的按钮单击；
    // 否则 Enter/Space 激活当前焦点按钮。初始焦点是 Keep，所以盲回车只会保留进度。
    let escape = ui.key_pressed(Key::Escape);
    let activate = ui.key_pressed(Key::Enter) || ui.key_pressed(Key::Space);
    if escape {
        Some(Choice::Continue)
    } else if let Some(choice) = clicked {
        Some(choice)
    } else if activate {
        Some(focus)
    } else {
        None
    }
}

// `Ui::local_mut` 的键：只在当前 Ui 容器作用域内保存键盘焦点。
const FOCUS_KEY: &str = "cpui-cancel-ask-focus";

/// 最新的 `NativeButton`（ui/app.slint 289-333）在 CPUI 里的实现。
///
/// 外观逐项对应 Slint：
/// * 高 26px，宽由调用方固定为 92/128/104；
/// * 外圈 1px：焦点按钮（默认是“保留进度”）用 `dlg-focus`，其余用 `dlg-btn-border`；
/// * 外圆角 5，内填充内缩 1px、圆角 4，常态 `dlg-btn-fill`，悬停 `dlg-btn-fill-hover`；
/// * 文字 12px 常规、`dlg-text`、水平垂直居中；
/// * 只由真实单击（释放）报告 clicked，不注册 Tab 停靠点、不抢 Enter；键盘路由由 `show` 统一处理。
///
/// 通过 `Ui::add(...).aria_role(Role::Button).aria_label(label)` 给外层盒子一个稳定可访问
/// 角色与名称：新 CPUI 的 UI 自动化/读屏看到的是 `Role::Button`，名称与可见文字完全一致，
/// 内部文字节点被 Button 角色吞并（不会重复朗读）。
fn native_button(
    ui: &mut Ui<'_>,
    label: &'static str,
    width: f32,
    focused: bool,
    theme: &CancelTheme,
) -> bool {
    ui.add(NativeButtonSpec {
        label,
        width,
        focused,
        theme: *theme,
    })
    .aria_role(Role::Button)
    .aria_label(label)
    .clicked()
}

struct NativeButtonSpec {
    label: &'static str,
    width: f32,
    focused: bool,
    theme: CancelTheme,
}

impl Widget for NativeButtonSpec {
    fn show(self, ui: &mut Ui<'_>) -> Response {
        let theme = self.theme;
        let border = if self.focused {
            theme.focus_border
        } else {
            theme.button_border
        };
        // CPUI 的不透明填充 + 实线描边：先以 border 色铺圆角 5 的外框，再用内缩 1px、圆角 4
        // 铺 button_fill，得到 Slint NativeButton 的“1px 焦点环/灰描边 + 内层 body”。
        let style = Style::row()
            .size(self.width, ACTION_ROW_HEIGHT)
            .rounded(BUTTON_RADIUS)
            .bg(theme.button_fill)
            .border(BUTTON_BORDER, border);
        let (_, response) = ui
            .container(style)
            // ta.has-hover ? HfxTheme.dlg-btn-fill-hover : HfxTheme.dlg-btn-fill
            .hover(|style| style.bg(theme.button_fill_hover))
            .children_with_response(|ui| {
                // NativeButton 的文字：width: parent.width - 16px; x: 8px; 居中；12px 常规 dlg-text。
                // 用整宽居中文字（左右各 9px 的视觉内边距由宽度 92/128/104 与字形自然形成）。
                ui.text(self.label)
                    .text_size(TEXT_SIZE)
                    .line_height(TEXT_LINE_HEIGHT)
                    .font_normal()
                    .text_color(theme.text)
                    .w_fill()
                    .text_align(Align::Center);
            });
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen, Theme as CpuiTheme};

    // 最新 ui/app.slint CancelAskWindow 459, 488, 495-497, 503-505, 519, 524, 529 的逐字文案。
    const RECEIVE_TITLE: &str = "取消接收";
    const SEND_TITLE: &str = "取消发送";
    const RECEIVE_QUESTION: &str = "取消接收？";
    const SEND_QUESTION: &str = "取消发送？";
    const RECEIVE_BODY: &str = "已经收到的部分怎么处理？（选好之后就停，这几秒传输先照常跑）";
    const SEND_BODY: &str = "电脑上的源文件无论怎么选都不会删除；选择后会请求中断发送。";
    const RECEIVE_HINT: &str = "保留进度：留半截文件和续传记录，下次接着传；不保留：删掉。";
    const SEND_HINT: &str = "保留进度：仅请手机尽量保留已收部分/续传记录以便续传，不保证保留；不保留：仅请求手机删除本轮已接收文件与续传记录（可能含已写完文件），手机未确认前不代表已删除。";
    const CONTINUE_RECEIVE: &str = "继续接收";
    const CONTINUE_SEND: &str = "继续发送";

    /// 最小宿主替身：每帧调用 `show`，记录视图报告（reports）与真正提交的次数（submissions）。
    /// `close_on_report == true` 模拟正确宿主：首次 Some 后立即关窗且只提交一次。
    /// `close_on_report == false` 模拟忘记关窗的宿主，用来验证视图没有“已提交”闩锁。
    struct Harness {
        direction: Direction,
        theme: CancelTheme,
        close_on_report: bool,
        open: bool,
        reports: Vec<Choice>,
        submissions: Vec<Choice>,
    }

    impl Harness {
        fn new(direction: Direction) -> Self {
            Self {
                direction,
                theme: CancelTheme::light(),
                close_on_report: true,
                open: true,
                reports: Vec::new(),
                submissions: Vec::new(),
            }
        }

        fn keep_open(direction: Direction) -> Self {
            Self {
                close_on_report: false,
                ..Self::new(direction)
            }
        }
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if !self.open {
                return;
            }
            if let Some(choice) = show(ui, self.direction, &self.theme) {
                self.reports.push(choice);
                // 宿主的幂等闸门：只提交第一次意图；正确宿主随后立刻关窗（open = false）。
                if self.submissions.is_empty() {
                    self.submissions.push(choice);
                }
                if self.close_on_report {
                    self.open = false;
                }
            }
        }
    }

    fn setup(direction: Direction) -> (Context, Offscreen, Harness) {
        let target = Offscreen::new(WINDOW_WIDTH, WINDOW_HEIGHT, 1.0)
            .expect("CPUI Offscreen needs a usable system font");
        let ctx = Context::new(CpuiTheme::light());
        (ctx, target, Harness::new(direction))
    }

    /// 一颗 Role::Button 的可访问名字与 bounds (x0, y0, x1, y1)。
    fn button_nodes(ctx: &Context) -> Vec<(String, (f32, f32, f32, f32))> {
        let tree = ctx.accessibility();
        let mut out = Vec::new();
        for (_, node) in &tree.nodes {
            if node.role() == Role::Button {
                let label = node.label().expect("every accessible button has a name");
                let b = node.bounds().expect("every accessible button has bounds");
                out.push((
                    label.to_owned(),
                    (b.x0 as f32, b.y0 as f32, b.x1 as f32, b.y1 as f32),
                ));
            }
        }
        out.sort_by(|a, b| a.1 .0.partial_cmp(&b.1 .0).expect("finite button bounds"));
        out
    }

    /// 读屏读到的提示文字（Role::Label 的 value/label）。
    fn read_labels(ctx: &Context) -> Vec<String> {
        let tree = ctx.accessibility();
        let mut out = Vec::new();
        for (_, node) in &tree.nodes {
            if node.role() == Role::Label {
                if let Some(text) = node.label().or_else(|| node.value()) {
                    out.push(text.to_owned());
                }
            }
        }
        out.sort();
        out
    }

    fn buttons_named(ctx: &Context) -> Vec<String> {
        let mut names: Vec<String> = button_nodes(ctx)
            .into_iter()
            .map(|(label, _)| label)
            .collect();
        names.sort();
        names
    }

    fn button_center(ctx: &Context, label: &str) -> (f32, f32) {
        let (_, (x0, y0, x1, y1)) = button_nodes(ctx)
            .into_iter()
            .find(|(name, _)| name.as_str() == label)
            .unwrap_or_else(|| panic!("no accessible button named {label}"));
        ((x0 + x1) / 2.0, (y0 + y1) / 2.0)
    }

    fn release_pointer(ctx: &mut Context) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        ctx.input.secondary = false;
        ctx.input.keys.clear();
        ctx.input.shift = false;
    }

    fn press_key(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, key: Key) {
        ctx.input.keys.push(key);
        ctx.frame(target, app);
        ctx.input.keys.clear();
    }

    /// 真实的 CPUI 主键单击：按下并保持一帧（此时绝不返回），再在原按钮上释放。
    /// 释放帧必须恰好新增一个报告；关窗后的收尾帧不得再报告/提交。
    fn click(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut Harness,
        label: &str,
        want: Choice,
    ) {
        let at = button_center(ctx, label);
        let before = app.reports.len();
        let submitted_before = app.submissions.len();
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(target, app);
        assert_eq!(
            app.reports.len(),
            before,
            "a press alone must not choose {label}"
        );
        assert_eq!(
            app.submissions.len(),
            submitted_before,
            "a press alone must not submit {label}"
        );
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(target, app);
        assert_eq!(
            app.reports.last(),
            Some(&want),
            "releasing on {label} must report {want:?}"
        );
        assert_eq!(
            app.reports.len(),
            before + 1,
            "one release must report exactly once"
        );
        release_pointer(ctx);
        ctx.frame(target, app);
        ctx.frame(target, app);
        assert_eq!(
            app.reports.len(),
            before + 1,
            "quiet settle frames must not report {label} again"
        );
        // 正确宿主首次报告后 submissions 恰好 +1；keep_open 的故意失职宿主受自身闸门保护，
        // 可能仍是旧值。一次性提交在各测试里按宿主模型显式断言。
        assert!(
            app.submissions.len() <= submitted_before + 1,
            "one click can never cause more than one submission"
        );
    }

    #[test]
    fn both_directions_show_latest_copy_and_accessible_button_names() {
        // 纯文案先行：即使环境没有字体也能确认与最新 Slint 逐字一致。
        let receive = copy_for(Direction::Receive);
        assert_eq!(receive.title, RECEIVE_TITLE);
        assert_eq!(receive.question, RECEIVE_QUESTION);
        assert_eq!(receive.body, RECEIVE_BODY);
        assert_eq!(receive.hint, RECEIVE_HINT);
        assert_eq!(receive.continue_label, CONTINUE_RECEIVE);
        let send = copy_for(Direction::Send);
        assert_eq!(send.title, SEND_TITLE);
        assert_eq!(send.question, SEND_QUESTION);
        assert_eq!(send.body, SEND_BODY);
        assert_eq!(send.hint, SEND_HINT);
        assert_eq!(send.continue_label, CONTINUE_SEND);

        for (direction, title, question, body, hint, continue_label) in [
            (
                Direction::Receive,
                RECEIVE_TITLE,
                RECEIVE_QUESTION,
                RECEIVE_BODY,
                RECEIVE_HINT,
                CONTINUE_RECEIVE,
            ),
            (
                Direction::Send,
                SEND_TITLE,
                SEND_QUESTION,
                SEND_BODY,
                SEND_HINT,
                CONTINUE_SEND,
            ),
        ] {
            let (mut ctx, mut target, mut app) = setup(direction);
            let first = ctx.frame(&mut target, &mut app);
            assert_eq!(first.title.as_deref(), Some(title), "window title");
            assert!(
                app.reports.is_empty(),
                "opening the view alone must not choose"
            );
            assert!(app.submissions.is_empty());

            // 读屏：问句/正文/提示是三个 Label，三颗按钮是三个名称与可见文字一致的 Button。
            let mut want_labels = vec![question.to_owned(), body.to_owned(), hint.to_owned()];
            want_labels.sort();
            assert_eq!(
                read_labels(&ctx),
                want_labels,
                "visible prompt copy for {title}"
            );
            let mut want_buttons = vec![
                continue_label.to_owned(),
                DISCARD_LABEL.to_owned(),
                KEEP_LABEL.to_owned(),
            ];
            want_buttons.sort();
            assert_eq!(
                buttons_named(&ctx),
                want_buttons,
                "three accessible buttons named by their visible text"
            );

            // 最新 NativeButton 几何（逻辑像素，不含字体像素）：26 高、92/128/104 宽、间距 8、
            // 距右/下内边距 16——由此三颗按钮的盒子完全确定，与系统字体无关。
            let nodes = button_nodes(&ctx);
            assert_eq!(nodes.len(), 3);
            let expected = [
                (continue_label, 92.0_f32, 68.0_f32, 160.0_f32),
                (DISCARD_LABEL, 128.0_f32, 168.0_f32, 296.0_f32),
                (KEEP_LABEL, 104.0_f32, 304.0_f32, 408.0_f32),
            ];
            for ((label, (x0, y0, x1, y1)), (want_label, width, want_x0, want_x1)) in
                nodes.iter().zip(expected)
            {
                let (x0, y0, x1, y1) = (*x0, *y0, *x1, *y1);
                assert_eq!(label.as_str(), want_label);
                assert!(
                    (x0 - want_x0).abs() < 0.01,
                    "{label} left edge {x0} != {want_x0}"
                );
                assert!(
                    (x1 - want_x1).abs() < 0.01,
                    "{label} right edge {x1} != {want_x1}"
                );
                assert!(
                    (x1 - x0 - width).abs() < 0.01,
                    "{label} width {} != {width}",
                    x1 - x0
                );
                assert!(
                    (y0 - 130.0).abs() < 0.01,
                    "{label} top {y0} != 130 (172-16-26)"
                );
                assert!(
                    (y1 - 156.0).abs() < 0.01,
                    "{label} bottom {y1} != 156 (172-16)"
                );
            }
        }
    }

    #[test]
    fn pc_sender_copy_states_source_files_survive_and_phone_outcomes_are_only_requests() {
        let send = copy_for(Direction::Send);
        let receive = copy_for(Direction::Receive);
        // PC source files are never deleted by either choice.
        assert!(send.body.contains("电脑上的源文件"));
        assert!(send.body.contains("无论怎么选都不会删除"));
        assert!(send.body.contains("请求中断发送"));
        // Keep is only a best-effort request to the phone, never a guarantee.
        assert!(send
            .hint
            .contains("仅请手机尽量保留已收部分/续传记录以便续传"));
        assert!(send.hint.contains("不保证保留"));
        // Discard is only a request for this round's received files and resume
        // records, may include already-finished files, and deletion is unconfirmed.
        assert!(send.hint.contains("仅请求手机删除本轮已接收文件与续传记录"));
        assert!(send.hint.contains("可能含已写完文件"));
        assert!(send.hint.contains("手机未确认前不代表已删除"));
        // Never the old phone-as-sender / receive-local-deletion misleading copy.
        for wrong in [
            "手机上已经收到的部分怎么处理",
            "手机留着已收到的部分",
            "让手机删掉",
            "留半截文件",
            "删掉。",
            "已经收到的部分",
        ] {
            assert!(!send.body.contains(wrong), "send body: {wrong}");
            assert!(!send.hint.contains(wrong), "send hint: {wrong}");
        }
        // Receive direction remains verbatim and never borrows PC-sender copy.
        assert_eq!(receive.body, RECEIVE_BODY);
        assert_eq!(receive.hint, RECEIVE_HINT);
        assert_ne!(send.hint, receive.hint);
        assert_ne!(send.body, receive.body);

        // Fixed 424x172 layout budget: body fits one 388px line at 12px, hint
        // fits three lines inside the 392px inner width, keeping total text
        // lines at five (the same layout height as before).
        let inner = (WINDOW_WIDTH - 2.0 * DIALOG_PADDING as f32) as usize;
        let body_chars = send.body.chars().count();
        let hint_chars = send.hint.chars().count();
        assert!(
            body_chars * TEXT_SIZE as usize <= BODY_WIDTH as usize,
            "body={body_chars}"
        );
        assert!(
            hint_chars * TEXT_SIZE as usize <= inner * 3,
            "hint={hint_chars}"
        );
        assert!(
            hint_chars > inner / TEXT_SIZE as usize,
            "send hint exercises wrapping"
        );
        assert_eq!(WINDOW_WIDTH as i32, 424);
        assert_eq!(WINDOW_HEIGHT as i32, 172);
    }

    #[test]
    fn each_completed_primary_click_reports_only_its_own_choice() {
        for direction in [Direction::Receive, Direction::Send] {
            let copy = copy_for(direction);
            for (label, want) in [
                (copy.continue_label, Choice::Continue),
                (KEEP_LABEL, Choice::KeepProgress),
                (DISCARD_LABEL, Choice::DiscardPartial),
            ] {
                let (mut ctx, mut target, mut app) = setup(direction);
                ctx.frame(&mut target, &mut app);
                assert!(app.reports.is_empty(), "opening must not choose");
                click(&mut ctx, &mut target, &mut app, label, want);
                assert_eq!(app.reports, vec![want]);
                assert_eq!(app.submissions, vec![want]);
                assert!(!app.open, "host closed the view after the first Some");
                // 宿主已关窗：继续驱动（模拟窗口系统收尾帧）也不能产生第二次提交。
                ctx.frame(&mut target, &mut app);
                ctx.frame(&mut target, &mut app);
                assert_eq!(app.reports, vec![want]);
                assert_eq!(app.submissions, vec![want]);
            }
        }
    }

    #[test]
    fn a_held_press_drag_off_right_click_or_press_outside_never_chooses() {
        let (mut ctx, mut target, mut app) = setup(Direction::Send);
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());

        // 在“不保留，删掉”上按下并按住多帧：没有释放就绝不返回，尤其不能返回 Discard。
        let discard = button_center(&ctx, DISCARD_LABEL);
        let keep = button_center(&ctx, KEEP_LABEL);
        ctx.input.pointer = Some(discard);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty(), "a press alone must not discard");
        for _ in 0..3 {
            // 仍按住（down == true），只是没有新的 pressed 事件。
            ctx.frame(&mut target, &mut app);
            assert!(
                app.reports.is_empty(),
                "a held, unreleased press must not choose"
            );
        }

        // 按住拖到“保留进度”上再释放：既不是 Discard 也不是 Keep，没有任何选择。
        ctx.input.pointer = Some(keep);
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);
        assert!(
            app.reports.is_empty(),
            "a drag-off release must not choose the other button"
        );
        release_pointer(&mut ctx);
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());

        // 右键点“不保留，删掉”不是主键单击。
        ctx.input.pointer = Some(discard);
        ctx.input.secondary = true;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty(), "a right click must not discard");
        ctx.input.secondary = false;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());

        // 主键按在空白背景上，再滑到“不保留，删掉”上释放：按下不属于任何按钮，不返回。
        ctx.input.pointer = Some((12.0, 80.0));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());
        ctx.input.pressed = false;
        ctx.input.pointer = Some(discard);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);
        assert!(
            app.reports.is_empty(),
            "a press that began outside a button is not its click"
        );
        release_pointer(&mut ctx);
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());
        assert!(app.submissions.is_empty());
    }

    #[test]
    fn escape_alone_is_continue_and_wins_the_same_frame_over_release_or_enter() {
        // Escape 单独按下。
        for direction in [Direction::Receive, Direction::Send] {
            let (mut ctx, mut target, mut app) = setup(direction);
            ctx.frame(&mut target, &mut app);
            press_key(&mut ctx, &mut target, &mut app, Key::Escape);
            assert_eq!(app.reports, vec![Choice::Continue]);
            assert_eq!(app.submissions, vec![Choice::Continue]);
            ctx.frame(&mut target, &mut app);
            assert_eq!(app.reports, vec![Choice::Continue]);
        }

        // 同一帧：在“不保留，删掉”上完成释放 + Escape。Escape 优先 → Continue，不是 Discard。
        let (mut ctx, mut target, mut app) = setup(Direction::Send);
        ctx.frame(&mut target, &mut app);
        let discard = button_center(&ctx, DISCARD_LABEL);
        ctx.input.pointer = Some(discard);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty(), "a press alone must not discard");
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.input.keys.push(Key::Escape);
        ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.reports,
            vec![Choice::Continue],
            "Escape must win over a same-frame release on Discard"
        );
        ctx.input.keys.clear();
        release_pointer(&mut ctx);
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.reports, vec![Choice::Continue]);
        assert_eq!(app.submissions, vec![Choice::Continue]);

        // 同一帧：焦点已被 Tab 移到 Discard 后 Enter + Escape 同时到达。仍返回 Continue。
        let (mut ctx, mut target, mut app) = setup(Direction::Send);
        ctx.frame(&mut target, &mut app);
        press_key(&mut ctx, &mut target, &mut app, Key::Tab);
        press_key(&mut ctx, &mut target, &mut app, Key::Tab);
        assert!(app.reports.is_empty(), "Tab alone must not choose");
        ctx.input.keys.push(Key::Enter);
        ctx.input.keys.push(Key::Escape);
        ctx.frame(&mut target, &mut app);
        ctx.input.keys.clear();
        assert_eq!(
            app.reports,
            vec![Choice::Continue],
            "Escape must win over Enter on a non-default focused button"
        );
    }

    #[test]
    fn default_focus_is_keep_and_blind_enter_or_space_never_discards() {
        for direction in [Direction::Receive, Direction::Send] {
            // 打开本身不返回；随后第一次盲按 Enter → KeepProgress（默认焦点/默认按钮）。
            let (mut ctx, mut target, mut app) = setup(direction);
            ctx.frame(&mut target, &mut app);
            assert!(app.reports.is_empty(), "opening itself must not choose");
            ctx.frame(&mut target, &mut app);
            assert!(app.reports.is_empty(), "a quiet frame must not choose");
            press_key(&mut ctx, &mut target, &mut app, Key::Enter);
            assert_eq!(
                app.reports,
                vec![Choice::KeepProgress],
                "blind Enter must activate the default KeepProgress button"
            );
            assert!(!app.reports.contains(&Choice::DiscardPartial));
            assert_eq!(app.submissions, vec![Choice::KeepProgress]);

            // 新对话框：默认 Space 同样只激活 KeepProgress。
            let (mut ctx, mut target, mut app) = setup(direction);
            ctx.frame(&mut target, &mut app);
            press_key(&mut ctx, &mut target, &mut app, Key::Space);
            assert_eq!(app.reports, vec![Choice::KeepProgress]);
            assert!(!app.reports.contains(&Choice::DiscardPartial));
        }

        // 键盘焦点确实可移动，但只有用户明确按 Tab 才离开 Keep。
        // 视觉顺序：继续接收/发送 → 不保留，删掉 → 保留进度（默认）。
        let (mut ctx, mut target, mut app) = setup(Direction::Send);
        ctx.frame(&mut target, &mut app);
        press_key(&mut ctx, &mut target, &mut app, Key::Tab); // Keep -> Continue
        assert!(app.reports.is_empty(), "Tab alone must not choose");
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![Choice::Continue]);

        // Tab 两次：Keep -> Continue -> DiscardPartial；此后 Enter 才激活用户明确聚焦的 Discard。
        let (mut ctx, mut target, mut app) = setup(Direction::Send);
        ctx.frame(&mut target, &mut app);
        press_key(&mut ctx, &mut target, &mut app, Key::Tab);
        press_key(&mut ctx, &mut target, &mut app, Key::Tab);
        assert!(app.reports.is_empty(), "Tab alone must not choose");
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(
            app.reports,
            vec![Choice::DiscardPartial],
            "Enter activates Discard only after explicit keyboard focus moved there"
        );

        // Shift+Tab 反向循环：从默认 Keep 反向一步到 DiscardPartial。
        let (mut ctx, mut target, mut app) = setup(Direction::Send);
        ctx.frame(&mut target, &mut app);
        ctx.input.shift = true;
        press_key(&mut ctx, &mut target, &mut app, Key::Tab);
        ctx.input.shift = false;
        assert!(app.reports.is_empty());
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![Choice::DiscardPartial]);
    }

    #[test]
    fn one_report_is_submitted_once_and_the_view_has_no_submitted_latch() {
        // 正确宿主：关窗后即便继续收到收尾帧，也不再报告/提交。已在 click 中断言；这里再显式
        // 驱动多帧并检查报告与提交都只有一次。
        let (mut ctx, mut target, mut app) = setup(Direction::Receive);
        ctx.frame(&mut target, &mut app);
        click(
            &mut ctx,
            &mut target,
            &mut app,
            KEEP_LABEL,
            Choice::KeepProgress,
        );
        assert_eq!(app.reports, vec![Choice::KeepProgress]);
        assert_eq!(app.submissions, vec![Choice::KeepProgress]);
        assert!(!app.open);
        for _ in 0..5 {
            ctx.frame(&mut target, &mut app);
        }
        assert_eq!(
            app.reports,
            vec![Choice::KeepProgress],
            "no duplicate report after close"
        );
        assert_eq!(
            app.submissions,
            vec![Choice::KeepProgress],
            "host submits exactly once"
        );

        // 忘记关窗的宿主：视图不记忆“已经返回过”。释放后的安静帧不会再返回 Some；
        // 只有出现新的完整单击才会再次报告（新用户动作）。因此一次性必须由宿主关窗保证。
        let target = Offscreen::new(WINDOW_WIDTH, WINDOW_HEIGHT, 1.0)
            .expect("CPUI Offscreen needs a usable system font");
        let mut ctx = Context::new(CpuiTheme::light());
        let mut target = target;
        let mut app = Harness::keep_open(Direction::Send);
        ctx.frame(&mut target, &mut app);
        click(
            &mut ctx,
            &mut target,
            &mut app,
            DISCARD_LABEL,
            Choice::DiscardPartial,
        );
        assert!(app.open, "this host keeps the view open");
        assert_eq!(app.reports, vec![Choice::DiscardPartial]);
        // 安静帧：没有新输入，视图不会重复报告旧事件。
        for _ in 0..3 {
            ctx.frame(&mut target, &mut app);
        }
        assert_eq!(
            app.reports,
            vec![Choice::DiscardPartial],
            "a quiet frame after Some returns None, not the old choice again"
        );
        assert_eq!(app.submissions, vec![Choice::DiscardPartial]);
        // 视图无状态：第二次完整单击是一次新的用户动作，会再次返回 Some；宿主的闸门仍只提交一次。
        click(
            &mut ctx,
            &mut target,
            &mut app,
            DISCARD_LABEL,
            Choice::DiscardPartial,
        );
        assert_eq!(
            app.reports,
            vec![Choice::DiscardPartial, Choice::DiscardPartial],
            "each new completed click is reported on its own frame"
        );
        assert_eq!(
            app.submissions,
            vec![Choice::DiscardPartial],
            "the host's once-only gate holds"
        );
    }

    #[test]
    fn default_light_and_dark_theme_values_match_latest_hfx_theme() {
        let light = CancelTheme::light();
        assert!(!light.dark);
        assert_eq!(light.dialog_background, Color::hex(0xF0F0F0));
        assert_eq!(light.text, Color::hex(0x000000));
        assert_eq!(light.secondary_text, Color::hex(0x5F5F5F));
        assert_eq!(light.tertiary_text, Color::hex(0x8A8A8A));
        assert_eq!(light.button_fill, Color::hex(0xFDFDFD));
        assert_eq!(light.button_fill_hover, Color::hex(0xF5F5F5));
        assert_eq!(light.button_border, Color::hex(0xD0D0D0));
        assert_eq!(light.focus_border, Color::hex(0x0078D4));

        let dark = CancelTheme::dark();
        assert!(dark.dark);
        assert_eq!(dark.dialog_background, Color::hex(0x202020));
        assert_eq!(dark.text, Color::hex(0xFFFFFF));
        assert_eq!(dark.secondary_text, Color::hex(0xCFCFCF));
        assert_eq!(dark.tertiary_text, Color::hex(0x9B9B9B));
        assert_eq!(dark.button_fill, Color::hex(0x2B2B2B));
        assert_eq!(dark.button_fill_hover, Color::hex(0x323232));
        assert_eq!(dark.button_border, Color::hex(0x3A3A3A));
        assert_eq!(dark.focus_border, Color::hex(0x4CC2FF));

        assert_eq!(CancelTheme::default(), light);
        assert_eq!(CancelTheme::from_dark(false), light);
        assert_eq!(CancelTheme::from_dark(true), dark);
        assert_eq!(Choice::DEFAULT, Choice::KeepProgress);

        // 调用方可完全自定义主题（宿主输入，而非视图读全局）：传入深色值也能正常绘制并报告。
        let mut app = Harness::new(Direction::Send);
        app.theme = CancelTheme::dark();
        let mut target = Offscreen::new(WINDOW_WIDTH, WINDOW_HEIGHT, 1.0)
            .expect("CPUI Offscreen needs a usable system font");
        let mut ctx = Context::new(CpuiTheme::light());
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());
        assert_eq!(buttons_named(&ctx).len(), 3);
        click(
            &mut ctx,
            &mut target,
            &mut app,
            KEEP_LABEL,
            Choice::KeepProgress,
        );
        assert_eq!(app.submissions, vec![Choice::KeepProgress]);
    }

    #[test]
    fn title_bar_close_contract_is_continue_not_keep_or_discard() {
        // const fn：可在常量上下文直接使用，宿主可把它当关闭事件的固定映射。
        const CLOSING: Choice = closing_choice();
        assert_eq!(CLOSING, Choice::Continue);
        assert_eq!(closing_choice(), Choice::Continue);
        // 明确不是默认按钮 Keep，也绝不是破坏性的 Discard；与盲回车默认值不同。
        assert_ne!(closing_choice(), Choice::KeepProgress);
        assert_ne!(closing_choice(), Choice::DiscardPartial);
        assert_ne!(closing_choice(), Choice::DEFAULT);
        assert!(matches!(closing_choice(), Choice::Continue));
    }

    #[test]
    fn offscreen_sender_dialog_draws_every_wrapped_line_above_the_buttons() {
        // Light theme background is #F0F0F0; buttons are opaque fills at
        // y=130..156 with no anti-aliased ink outside their boxes. Actual
        // raster proof (not just character-count arithmetic): the old sender
        // copy had two body lines and one/two hint lines; the longer accurate
        // phone wording must still show its full third hint line above them.
        let (mut ctx, mut target, mut app) = setup(Direction::Send);
        ctx.frame(&mut target, &mut app);
        let button_top = button_nodes(&ctx)
            .iter()
            .map(|(_, (_, y0, _, _))| *y0)
            .fold(f32::INFINITY, f32::min)
            .floor() as usize;
        assert_eq!(button_top, 130);
        let s = target.snapshot();
        let (sw, sh) = (s.width as usize, s.height as usize);
        assert_eq!((sw, sh), (WINDOW_WIDTH as usize, WINDOW_HEIGHT as usize));
        let bg = 0x00f0_f0f0u32;
        let mut text_runs: Vec<(usize, usize)> = Vec::new();
        let mut start = None;
        for y in 0..button_top {
            let has_ink = (0..sw).any(|x| (s.pixels[y * sw + x] & 0x00ff_ffff) != bg);
            match (has_ink, start) {
                (true, None) => start = Some(y),
                (false, Some(first)) => {
                    text_runs.push((first, y - 1));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(first) = start {
            text_runs.push((first, button_top - 1));
        }
        // Question + one-line source-file body + three wrapped hint lines.
        assert_eq!(
            text_runs.len(),
            5,
            "expected five visible text line bands above buttons, got {text_runs:?}"
        );
        let (last_top, last_bottom) = *text_runs.last().expect("hint raster band");
        assert!(
            last_bottom + 8 <= button_top,
            "last hint line ({last_top}..={last_bottom}) must stay clear of buttons at {button_top}"
        );
        // The last hint line carries real visible glyph pixels, not an empty or
        // clipped final row band.
        let ink_rows = (last_top..=last_bottom)
            .filter(|&y| (0..sw).any(|x| (s.pixels[y * sw + x] & 0x00ff_ffff) != bg))
            .count();
        assert!(ink_rows >= 8, "last hint line raster rows: {ink_rows}");
    }
}
