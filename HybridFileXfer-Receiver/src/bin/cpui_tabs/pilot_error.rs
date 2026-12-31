//! CPUI 试用版“错误信息”独立窗口、可导出错误报告与错误队列。
//!
//! 用户明确要求：去掉“日志”标签后，任何错误都应弹出独立错误信息窗口；点击
//! “导出错误信息”必须导出尽可能详尽、具体的错误上下文，而不是一行被截短的提示。
//!
//! 本模块遵守以下边界：
//! * 不读取系统注册表、不读取真实配置/日志/接收文件；应用信息、运行状态、内存日志
//!   与隔离日志文件尾部均由宿主采集后通过 [`ErrorReport::with_context`] 传入。
//! * 错误窗口只提示关键错误：类别 1 行、摘要最多 3 行（不超过 4 行），导出状态与操作
//!   按钮同行显示；不显示日志、运行状态、应用信息或冗长说明。
//! * [`ErrorReport::render_export`] 导出完整错误报告，不对任何字段做长度截断。
//! * 多条错误用有界队列保存：当前错误不会被新错误覆盖，关闭当前错误后自动显示下一条。
//! * 视图只通过 [`ErrorDialog::show`] 绘制并返回关闭意图；导出由对话框内部通过
//!   CPUI 的保存文件对话框（[`FileDialog::save_file`]）完成，导出成功或失败都不改变
//!   当前报告，也不自动关闭窗口。

use std::collections::VecDeque;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use cpui::accesskit::Role;
use cpui::{Align, Color, FileDialog, FileDialogOutcome, Key, Response, Style, Ui, Widget, Window};

/// 错误窗口标题栏标题。宿主打开独立窗口时应使用同一文案。
#[cfg(feature = "formal-release")]
pub(super) const ERROR_WINDOW_TITLE: &str = "错误信息";
#[cfg(not(feature = "formal-release"))]
pub(super) const ERROR_WINDOW_TITLE: &str = "错误信息 · CPUI 试用";

/// 错误窗口逻辑尺寸（宽, 高）。紧凑布局只容纳关键错误和两个操作按钮。
pub(super) const ERROR_WINDOW_SIZE: (f32, f32) = (480.0, 176.0);

/// 错误窗口的稳定标识。
pub(super) fn error_window() -> Window {
    Window::named("isolated-pilot-error-dialog")
}

/// 导出保存对话框在 CPUI 中的关联键。
pub(super) const ERROR_EXPORT_DIALOG_KEY: &str = "isolated-cpui-pilot-error-export";

/// 底部主操作按钮文案。
pub(super) const EXPORT_BUTTON_LABEL: &str = "导出错误信息";
/// 底部关闭按钮文案。
pub(super) const CLOSE_BUTTON_LABEL: &str = "关闭";

/// 等待队列的硬上界：只限制排队项，不丢弃当前正在显示的错误。
const ERROR_QUEUE_LIMIT: usize = 32;

/// 弹窗正文固定为“类别 1 行 + 摘要最多 3 行”，导出状态与按钮在同一行，严格不超过 5 行。
const BRIEF_CATEGORY_LINES: u32 = 1;
const BRIEF_SUMMARY_LINES: u32 = 3;
const BRIEF_FEEDBACK_LINES: u32 = 1;
const BRIEF_CATEGORY_MAX_CHARS: usize = 32;
const BRIEF_SUMMARY_MAX_CHARS: usize = 96;
const BRIEF_FEEDBACK_MAX_CHARS: usize = 40;

/// 导出文件使用的 UTF-8 BOM（便于 Windows 记事本正确识别中文）。
const UTF8_BOM: &[u8; 3] = b"\xEF\xBB\xBF";

const FOCUS_KEY: &str = "cpui-pilot-error-dialog-focus";
const DIALOG_PADDING: i32 = 16;
const DIALOG_SPACING: i32 = 8;
const ACTION_ROW_HEIGHT: f32 = 28.0;
const EXPORT_BUTTON_WIDTH: f32 = 128.0;
const CLOSE_BUTTON_WIDTH: f32 = 88.0;
const BUTTON_RADIUS: f32 = 5.0;
const BUTTON_BORDER: f32 = 1.0;

/// 一份不可截断的错误报告。由宿主采集并传入所有上下文。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ErrorReport {
    /// 错误类别/发生阶段，例如“六位码配对”“二维码扫码”“发送投递”。
    pub(super) category: String,
    /// 完整主错误消息（不截断）。
    pub(super) summary: String,
    /// 完整细节行：原因/设备/通道/操作/建议等。
    pub(super) details: Vec<String>,
    /// 发生时间（UTC 可读时间字符串）。
    pub(super) occurred_at: String,
    /// 应用信息键值行：版本、可执行文件、PID、OS/架构、数据/日志路径等。
    pub(super) app_info: Vec<String>,
    /// 运行状态摘要行：生命周期/会话/配置摘要等。
    pub(super) runtime_state: Vec<String>,
    /// 进程内内存日志环形缓冲行。
    pub(super) recent_logs: Vec<String>,
    /// 隔离 receiver.log 尾部行。
    pub(super) log_file_excerpt: Vec<String>,
}

impl ErrorReport {
    /// 创建报告并记录当前 UTC 时间；上下文默认全部为空，随后用 [`Self::with_context`] 补充。
    pub(super) fn new(
        category: impl Into<String>,
        summary: impl Into<String>,
        details: Vec<String>,
    ) -> Self {
        Self {
            category: category.into(),
            summary: summary.into(),
            details,
            occurred_at: utc_now_readable(),
            app_info: Vec::new(),
            runtime_state: Vec::new(),
            recent_logs: Vec::new(),
            log_file_excerpt: Vec::new(),
        }
    }

    /// 附加应用信息、运行状态、内存日志与隔离日志文件尾部；所有行原样保存、不截断。
    pub(super) fn with_context(
        mut self,
        app_info: Vec<String>,
        runtime_state: Vec<String>,
        recent_logs: Vec<String>,
        log_file_excerpt: Vec<String>,
    ) -> Self {
        self.app_info = app_info;
        self.runtime_state = runtime_state;
        self.recent_logs = recent_logs;
        self.log_file_excerpt = log_file_excerpt;
        self
    }

    /// 窗口标题下方的一行错误类别（可附带等待队列数量）。
    pub(super) fn brief_category(&self, queued: usize) -> String {
        let category = if self.category.trim().is_empty() {
            "错误信息"
        } else {
            self.category.as_str()
        };
        if queued > 0 {
            compact_for_brief(
                &format!("{category} · 另有 {queued} 条"),
                BRIEF_CATEGORY_MAX_CHARS,
            )
        } else {
            compact_for_brief(category, BRIEF_CATEGORY_MAX_CHARS)
        }
    }

    /// 窗口只显示的关键错误摘要：保留开头的核心信息，去掉多余空白并限长。
    /// 完整原文只写入导出报告。
    pub(super) fn brief_summary(&self) -> String {
        let summary = compact_for_brief(&self.summary, BRIEF_SUMMARY_MAX_CHARS);
        if summary.is_empty() {
            "发生未知错误".to_owned()
        } else {
            summary
        }
    }

    /// 导出文件内容：包含全部字段与完整日志行，使用清晰分隔标题，结尾带隐私提示。
    pub(super) fn render_export(&self) -> String {
        let mut out = String::new();
        #[cfg(feature = "formal-release")]
        out.push_str("HybridFileXfer · 错误报告\n");
        #[cfg(not(feature = "formal-release"))]
        out.push_str("HybridFileXfer CPUI 试用 · 错误报告\n");
        out.push_str("============================================================\n");
        out.push_str(&format!("错误类别：{}\n", self.category));
        out.push_str(&format!("发生时间：{}\n\n", self.occurred_at));
        out.push_str("【错误摘要】\n");
        out.push_str(&self.summary);
        out.push_str("\n\n【详细信息】\n");
        push_block(&mut out, &self.details, "（无补充详细信息）");
        out.push_str("\n【应用信息】\n");
        push_block(&mut out, &self.app_info, "（未提供应用信息）");
        out.push_str("\n【运行状态】\n");
        push_block(&mut out, &self.runtime_state, "（未提供运行状态）");
        out.push_str("\n【最近进程内日志】\n");
        push_block(&mut out, &self.recent_logs, "（无最近进程内日志）");
        out.push_str("\n【隔离日志文件尾部】\n");
        push_block(
            &mut out,
            &self.log_file_excerpt,
            "（无隔离日志文件内容，或尚未读取）",
        );
        out.push_str("\n------------------------------------------------------------\n");
        out.push_str(
            "说明：本错误报告由 HybridFileXfer 生成，内容为完整快照，未做截断；可能包含本机路径、设备名称/标识、配置与日志信息，请妥善保管。\n",
        );
        out
    }

    /// 导出保存对话框的默认文件名：`HybridFileXfer-CPUI-error-YYYYMMDD-HHMMSS.txt`（UTC）。
    pub(super) fn export_file_name(&self) -> String {
        format!("HybridFileXfer-CPUI-error-{}.txt", utc_now_compact())
    }
}

/// 把弹窗上的单行/多行文字压成紧凑形式：折叠换行与连续空白，超出字符上限时
/// 保留开头并用省略号结束。只用于弹窗显示，绝不影响导出报告中的完整原文。
fn compact_for_brief(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 || normalized.chars().count() <= max_chars {
        return normalized;
    }
    let mut out: String = normalized.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn push_block(out: &mut String, lines: &[String], empty: &str) {
    if lines.is_empty() {
        out.push_str(empty);
        out.push('\n');
    } else {
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
    }
}

/// 从 1970-01-01 起的天数换算公历 (year, month, day)（UTC）。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

fn utc_now_parts() -> (i64, u32, u32, u32, u32, u32) {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let days = (seconds / 86_400) as i64;
    let secs_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    (
        year,
        month,
        day,
        (secs_of_day / 3_600) as u32,
        ((secs_of_day % 3_600) / 60) as u32,
        (secs_of_day % 60) as u32,
    )
}

fn utc_now_readable() -> String {
    let (year, month, day, hour, minute, second) = utc_now_parts();
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

fn utc_now_compact() -> String {
    let (year, month, day, hour, minute, second) = utc_now_parts();
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// `ErrorDialog::show` 报告给宿主的用户意图；宿主收到后关闭独立错误窗口，
/// 并调用 [`ErrorDialog::close_active`] 推进队列。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ErrorAction {
    /// 用户点击“关闭”、按 Escape，或以键盘激活“关闭”。
    Close,
}

/// 错误窗口当前帧要显示的导出反馈。
#[derive(Clone, Debug, PartialEq, Eq)]
enum ExportFeedback {
    Info(String),
    Success(String),
    Error(String),
}

impl ExportFeedback {
    fn text(&self) -> &str {
        match self {
            Self::Info(text) | Self::Success(text) | Self::Error(text) => text,
        }
    }
}

/// 颜色集合：深/浅两套，不读系统全局主题。
#[derive(Clone, Copy, Debug, PartialEq)]
struct ErrorPalette {
    background: Color,
    text: Color,
    muted_text: Color,
    button_fill: Color,
    button_hover: Color,
    button_border: Color,
    focus_border: Color,
    danger: Color,
    success: Color,
}

impl ErrorPalette {
    fn light() -> Self {
        Self {
            background: Color::hex(0xF0F0F0),
            text: Color::hex(0x111111),
            muted_text: Color::hex(0x666666),
            button_fill: Color::hex(0xFDFDFD),
            button_hover: Color::hex(0xF0F0F0),
            button_border: Color::hex(0xC8C8C8),
            focus_border: Color::hex(0x0078D4),
            danger: Color::hex(0xA61B1B),
            success: Color::hex(0x116329),
        }
    }

    fn dark() -> Self {
        Self {
            background: Color::hex(0x202020),
            text: Color::hex(0xF5F5F5),
            muted_text: Color::hex(0xB0B0B0),
            button_fill: Color::hex(0x2B2B2B),
            button_hover: Color::hex(0x353535),
            button_border: Color::hex(0x4A4A4A),
            focus_border: Color::hex(0x4CC2FF),
            danger: Color::hex(0xFF9B90),
            success: Color::hex(0x7ADB9C),
        }
    }

    fn from_dark(dark: bool) -> Self {
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Close,
    Export,
}

fn cycle_focus(current: Focus, backwards: bool) -> Focus {
    match (current, backwards) {
        (Focus::Close, false) => Focus::Export,
        (Focus::Export, false) => Focus::Close,
        (Focus::Close, true) => Focus::Export,
        (Focus::Export, true) => Focus::Close,
    }
}

/// 查看保存对话框结果的内部中间值（避免跨 `Ui` 借用）。
enum DialogResult {
    None,
    Chosen(std::path::PathBuf),
    Cancelled,
    Unavailable,
}

/// 错误窗口控制器：当前报告、排队报告与导出反馈。
#[derive(Debug, Default)]
pub(super) struct ErrorDialog {
    active: Option<ErrorReport>,
    queue: VecDeque<ErrorReport>,
    feedback: Option<ExportFeedback>,
}

impl ErrorDialog {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 入队一条错误：没有当前错误时立即成为当前，否则进入有界等待队列。
    /// 队列满时只丢弃最旧的排队项，绝不丢弃当前正在显示的错误。
    pub(super) fn enqueue(&mut self, report: ErrorReport) {
        if self.active.is_none() {
            self.active = Some(report);
            self.feedback = None;
        } else {
            if self.queue.len() >= ERROR_QUEUE_LIMIT {
                self.queue.pop_front();
            }
            self.queue.push_back(report);
        }
    }

    pub(super) fn has_active(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn active(&self) -> Option<&ErrorReport> {
        self.active.as_ref()
    }

    /// 等待队列中的条数（不含当前显示的）。
    pub(super) fn queued_len(&self) -> usize {
        self.queue.len()
    }

    /// 当前导出反馈文本（用于宿主诊断与测试）。
    pub(super) fn feedback_text(&self) -> Option<&str> {
        self.feedback.as_ref().map(ExportFeedback::text)
    }

    /// 关闭当前错误并激活下一条排队错误；队列为空则回到无当前状态。
    pub(super) fn close_active(&mut self) {
        self.feedback = None;
        self.active = self.queue.pop_front();
    }

    /// 清空当前错误、等待队列与导出反馈。
    pub(super) fn clear(&mut self) {
        self.active = None;
        self.queue.clear();
        self.feedback = None;
    }

    /// 把当前报告完整写入指定路径（UTF-8 BOM + `render_export()`），并更新导出反馈。
    /// 没有当前报告或写入失败时返回中文可读错误；失败不会丢弃或修改报告。
    pub(super) fn export_current_to(&mut self, path: &Path) -> Result<(), String> {
        let Some(report) = self.active.as_ref() else {
            let message = "导出失败：当前没有可导出的错误信息（错误报告为空）".to_owned();
            self.feedback = Some(ExportFeedback::Error(message.clone()));
            return Err(message);
        };
        match write_error_report(path, report) {
            Ok(()) => {
                self.feedback = Some(ExportFeedback::Success("已导出".to_owned()));
                Ok(())
            }
            Err(error) => {
                let message = format!(
                    "导出失败：无法写入“{}”：{error}。错误报告仍保留，可重试导出。",
                    path.display()
                );
                self.feedback = Some(ExportFeedback::Error("导出失败，请检查保存位置".to_owned()));
                Err(message)
            }
        }
    }

    /// 绘制错误窗口内容并返回本帧用户意图。
    ///
    /// * 点击“导出错误信息”会调用
    ///   `ui.show_file_dialog(ERROR_EXPORT_DIALOG_KEY, FileDialog::save_file()...)`，
    ///   并在后续帧处理 `ui.file_dialog_outcome(ERROR_EXPORT_DIALOG_KEY)`：用户选好路径
    ///   即写入完整报告；取消不报错；写入失败或系统对话框不可用时在窗口内显示中文失败
    ///   信息并保留报告，可重试导出。
    /// * 点击“关闭”（或 Escape / 键盘激活“关闭”）返回 `Some(ErrorAction::Close)`；
    ///   本函数不自行清空报告或关闭窗口，由宿主处理。
    /// * 没有当前报告时不绘制，返回 `None`。
    pub(super) fn show(&mut self, ui: &mut Ui<'_>, dark: bool) -> Option<ErrorAction> {
        // 1. 先处理 CPUI 保存文件对话框的结果（借用 ui 的结果转为自有路径）。
        let outcome = match ui.file_dialog_outcome(ERROR_EXPORT_DIALOG_KEY) {
            Some(FileDialogOutcome::Chosen(paths)) => match paths.first() {
                Some(path) => DialogResult::Chosen(path.clone()),
                None => DialogResult::Cancelled,
            },
            Some(FileDialogOutcome::Cancelled) => DialogResult::Cancelled,
            Some(FileDialogOutcome::Unavailable) => DialogResult::Unavailable,
            _ => DialogResult::None,
        };
        match outcome {
            DialogResult::Chosen(path) => {
                let _ = self.export_current_to(&path);
            }
            DialogResult::Cancelled => {
                // 取消不报错：清掉“等待选择位置”的提示，保留当前报告。
                if self.active.is_some() {
                    self.feedback = None;
                }
            }
            DialogResult::Unavailable => {
                if self.active.is_some() {
                    self.feedback = Some(ExportFeedback::Error(
                        "无法打开保存位置，导出失败".to_owned(),
                    ));
                }
            }
            DialogResult::None => {}
        }

        let report = self.active.as_ref()?;
        let queued = self.queue.len();
        let category = report.brief_category(queued);
        let summary = report.brief_summary();
        let file_name = report.export_file_name();
        let palette = ErrorPalette::from_dark(dark);
        let (feedback_text, feedback_color) = match &self.feedback {
            Some(ExportFeedback::Info(text)) => (
                Some(compact_for_brief(text, BRIEF_FEEDBACK_MAX_CHARS)),
                palette.muted_text,
            ),
            Some(ExportFeedback::Success(text)) => (
                Some(compact_for_brief(text, BRIEF_FEEDBACK_MAX_CHARS)),
                palette.success,
            ),
            Some(ExportFeedback::Error(text)) => (
                Some(compact_for_brief(text, BRIEF_FEEDBACK_MAX_CHARS)),
                palette.danger,
            ),
            None => (None, palette.muted_text),
        };

        ui.set_title(ERROR_WINDOW_TITLE);

        let tab = ui.key_pressed(Key::Tab);
        let backwards = ui.input().shift;
        let focus = ui.local_mut(
            FOCUS_KEY,
            || Focus::Close,
            |focused| {
                if tab {
                    *focused = cycle_focus(*focused, backwards);
                }
                *focused
            },
        );

        let mut export_clicked = false;
        let mut close_clicked = false;

        ui.container(
            Style::column()
                .fill()
                .p(DIALOG_PADDING)
                .gap(DIALOG_SPACING)
                .justify_center()
                .bg(palette.background),
        )
        .children(|ui| {
            ui.text(category)
                .text_size(12.0)
                .line_height(18.0)
                .font_medium()
                .text_color(palette.danger)
                .truncate()
                .w_fill();
            ui.text(summary)
                .text_size(15.0)
                .line_height(22.0)
                .font_medium()
                .text_color(palette.text)
                .line_clamp(BRIEF_SUMMARY_LINES)
                .w_fill();

            // 底部一行：导出状态在左（空闲时不写说明），右侧先“导出错误信息”、后“关闭”。
            ui.container(
                Style::row()
                    .w_fill()
                    .h(ACTION_ROW_HEIGHT)
                    .gap(DIALOG_SPACING)
                    .items_center(),
            )
            .children(|ui| {
                if let Some(feedback) = feedback_text {
                    ui.text(feedback)
                        .text_size(12.0)
                        .line_height(16.0)
                        .font_normal()
                        .text_color(feedback_color)
                        .truncate()
                        .w_fill();
                } else {
                    ui.spacer();
                }
                if native_button(
                    ui,
                    EXPORT_BUTTON_LABEL,
                    EXPORT_BUTTON_WIDTH,
                    focus == Focus::Export,
                    &palette,
                ) {
                    export_clicked = true;
                }
                if native_button(
                    ui,
                    CLOSE_BUTTON_LABEL,
                    CLOSE_BUTTON_WIDTH,
                    focus == Focus::Close,
                    &palette,
                ) {
                    close_clicked = true;
                }
            });
        });

        let escape = ui.key_pressed(Key::Escape);
        let activate = ui.key_pressed(Key::Enter) || ui.key_pressed(Key::Space);
        if escape || close_clicked {
            return Some(ErrorAction::Close);
        }
        if export_clicked || (activate && focus == Focus::Export) {
            ui.show_file_dialog(ERROR_EXPORT_DIALOG_KEY, export_file_dialog(&file_name));
            self.feedback = Some(ExportFeedback::Info("请选择保存位置".to_owned()));
            return None;
        }
        if activate && focus == Focus::Close {
            return Some(ErrorAction::Close);
        }
        None
    }
}

/// 构造“导出错误信息”的保存文件对话框（独立函数便于单测其参数）。
fn export_file_dialog(file_name: &str) -> FileDialog {
    FileDialog::save_file()
        .title("导出错误信息")
        .filter("文本文件", &["txt"])
        .file_name(file_name)
}

/// 把报告以 UTF-8 BOM + 完整导出文本写入路径。
fn write_error_report(path: &Path, report: &ErrorReport) -> std::io::Result<()> {
    let body = report.render_export();
    let mut bytes = Vec::with_capacity(UTF8_BOM.len() + body.len());
    bytes.extend_from_slice(UTF8_BOM);
    bytes.extend_from_slice(body.as_bytes());
    std::fs::write(path, bytes)
}

fn native_button(
    ui: &mut Ui<'_>,
    label: &'static str,
    width: f32,
    focused: bool,
    palette: &ErrorPalette,
) -> bool {
    ui.add(NativeButtonSpec {
        label,
        width,
        focused,
        palette: *palette,
    })
    .aria_role(Role::Button)
    .aria_label(label)
    .clicked()
}

struct NativeButtonSpec {
    label: &'static str,
    width: f32,
    focused: bool,
    palette: ErrorPalette,
}

impl Widget for NativeButtonSpec {
    fn show(self, ui: &mut Ui<'_>) -> Response {
        let palette = self.palette;
        let border = if self.focused {
            palette.focus_border
        } else {
            palette.button_border
        };
        let style = Style::row()
            .size(self.width, ACTION_ROW_HEIGHT)
            .rounded(BUTTON_RADIUS)
            .bg(palette.button_fill)
            .border(BUTTON_BORDER, border);
        let (_, response) = ui
            .container(style)
            .hover(|style| style.bg(palette.button_hover))
            .children_with_response(|ui| {
                ui.text(self.label)
                    .text_size(12.0)
                    .line_height(14.0)
                    .font_normal()
                    .text_color(palette.text)
                    .w_fill()
                    .text_align(Align::Center);
            });
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, FileDialogKind, FrameOutput, Offscreen, Theme as CpuiTheme};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const LONG_SUMMARY_HEAD: &str = "PJZ110/配对与加密";
    const LONG_SUMMARY_TAIL: &str = "【长错误结尾标记-9F3A】";
    const DETAIL_TAIL: &str = "【长细节结尾标记-7C2B】";
    const APP_MARKER: &str = "应用信息标记：version=1.8.2-cpui-pilot；exe=C:\\Synthetic\\HybridFileXfer-Receiver-cpui-pilot.exe；pid=42424；os=windows/x86_64；data=C:\\Synthetic\\AppData\\HybridFileXfer；log=C:\\Synthetic\\AppData\\HybridFileXfer\\logs\\receiver.log";
    const RUNTIME_MARKER: &str = "运行状态标记：lifecycle=Stopped；session=none；profile=isolated-cpui-trial；config=只读摘要（合成）";
    const LOG_HEAD: &str = "内存日志首行标记-1A2B：启动隔离 CPUI 接收器";
    const LOG_TAIL: &str = "内存日志尾行标记-3C4D：配对失败，退出码 7";
    const FILE_LOG_HEAD: &str = "文件日志首行标记-5E6F：isolated receiver.log 合成开头";
    const FILE_LOG_TAIL: &str = "文件日志尾行标记-7081：isolated receiver.log 合成结尾";

    fn long_summary() -> String {
        let body =
            "手机没有开启「配对与加密」，无法建立可信连接；请先确认手机端开关后重试。".repeat(24);
        let summary = format!("{LONG_SUMMARY_HEAD} 失败：{body}{LONG_SUMMARY_TAIL}");
        assert!(summary.chars().count() > 500);
        summary
    }

    fn long_detail() -> String {
        let body = format!("[{LONG_SUMMARY_HEAD}] 阶段=六位码配对；设备=PJZ110（Android 15）；通道=USB/ADB；操作=verify_pairing；建议=确认手机开启“配对与加密”后重新发起配对。");
        format!(
            "根本原因：{}；{}",
            "配对握手被拒绝：NOT_PAIRED_ENCRYPTION_DISABLED；".repeat(30),
            format_args!("{body}{DETAIL_TAIL}")
        )
    }

    fn sample_report() -> ErrorReport {
        let mut recent_logs = Vec::new();
        for index in 0..6 {
            recent_logs.push(format!(
                "2026-12-28 22:00:0{index} UTC [INFO] 内存日志第 {index} 行，路径 C:\\Synthetic\\logs\\receiver.log，标记=LOG-{index}-MARKER-END"
            ));
        }
        recent_logs[0] = format!("{LOG_HEAD}，标记=LOG-0-MARKER-END");
        recent_logs[5] = format!("{LOG_TAIL}，标记=LOG-5-MARKER-END");
        let mut log_file_excerpt = Vec::new();
        for index in 0..5 {
            log_file_excerpt.push(format!(
                "[2026-12-28T22:00:0{index}Z] 文件日志第 {index} 行，隔离 receiver.log 内容，标记=FILE-LOG-{index}-MARKER-END"
            ));
        }
        log_file_excerpt[0] = format!("{FILE_LOG_HEAD}，标记=FILE-LOG-0-MARKER-END");
        log_file_excerpt[4] = format!("{FILE_LOG_TAIL}，标记=FILE-LOG-4-MARKER-END");
        ErrorReport::new(
            "六位码配对 / 配对与加密",
            long_summary(),
            vec![
                long_detail(),
                "设备：PJZ110（Android 15）".to_owned(),
                "通道：USB / ADB；操作：verify_pairing".to_owned(),
                "建议：在手机端开启「配对与加密」后重试".to_owned(),
            ],
        )
        .with_context(
            vec![
                APP_MARKER.to_owned(),
                "屏幕缩放：100%；UI 主题：深/浅双主题".to_owned(),
            ],
            vec![
                RUNTIME_MARKER.to_owned(),
                "配置摘要：pairing_dir=C:\\Synthetic\\pairing（合成）；自动启动=false".to_owned(),
            ],
            recent_logs,
            log_file_excerpt,
        )
    }

    fn unique_token(tag: &str) -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        format!(
            "hfx-cpui-pilot-error-test-{}-{}-{}-{}",
            std::process::id(),
            tag,
            nanos,
            count
        )
    }

    fn unique_temp_file(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("{}.txt", unique_token(tag)))
    }

    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        fn new(tag: &str) -> Self {
            Self {
                path: unique_temp_file(tag),
            }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    fn reset_input(ctx: &mut Context) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        ctx.input.secondary = false;
        ctx.input.keys.clear();
        ctx.input.shift = false;
        ctx.input.file_dialog = None;
        ctx.input.file_dialog_unavailable = None;
    }

    fn accessible_text(ctx: &Context) -> String {
        let mut parts = Vec::new();
        for (_, node) in &ctx.accessibility().nodes {
            if let Some(label) = node.label() {
                parts.push(label.to_owned());
            }
            if let Some(value) = node.value() {
                if Some(value) != node.label() {
                    parts.push(value.to_owned());
                }
            }
        }
        parts.join("\n")
    }

    fn buttons(ctx: &Context) -> Vec<(String, f32, f32)> {
        let mut out = Vec::new();
        for (_, node) in &ctx.accessibility().nodes {
            if node.role() == Role::Button {
                let label = node.label().expect("named button").to_owned();
                let bounds = node.bounds().expect("button bounds");
                out.push((
                    label,
                    ((bounds.x0 + bounds.x1) / 2.0) as f32,
                    ((bounds.y0 + bounds.y1) / 2.0) as f32,
                ));
            }
        }
        out
    }

    fn button_center(ctx: &Context, label: &str) -> (f32, f32) {
        buttons(ctx)
            .into_iter()
            .find(|(name, _, _)| name == label)
            .map(|(_, x, y)| (x, y))
            .unwrap_or_else(|| panic!("no accessible button named {label}"))
    }

    struct Harness {
        dialog: ErrorDialog,
        dark: bool,
        actions: Vec<ErrorAction>,
    }

    impl Harness {
        fn new(dialog: ErrorDialog, dark: bool) -> Self {
            Self {
                dialog,
                dark,
                actions: Vec::new(),
            }
        }
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(action) = self.dialog.show(ui, self.dark) {
                self.actions.push(action);
            }
        }
    }

    fn setup(report: ErrorReport, dark: bool) -> (Context, Offscreen, Harness) {
        let mut dialog = ErrorDialog::new();
        dialog.enqueue(report);
        let target = Offscreen::new(ERROR_WINDOW_SIZE.0, ERROR_WINDOW_SIZE.1, 1.0)
            .expect("CPUI Offscreen needs a usable system font");
        let theme = if dark {
            CpuiTheme::dark()
        } else {
            CpuiTheme::light()
        };
        let ctx = Context::new(theme);
        (ctx, target, Harness::new(dialog, dark))
    }

    fn press_key(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut Harness,
        key: Key,
    ) -> FrameOutput {
        reset_input(ctx);
        ctx.input.keys.push(key);
        let out = ctx.frame(target, app);
        reset_input(ctx);
        out
    }

    /// 真实按下并在同一按钮上释放；按下帧不得产生动作或打开导出对话框。
    fn click(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut Harness,
        label: &str,
    ) -> FrameOutput {
        reset_input(ctx);
        let at = button_center(ctx, label);
        let actions_before = app.actions.len();
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let press = ctx.frame(target, app);
        assert_eq!(
            app.actions.len(),
            actions_before,
            "press alone must not report an action: {label}"
        );
        assert!(
            press.file_dialog.is_none(),
            "press alone must not open the export dialog: {label}"
        );
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        let out = ctx.frame(target, app);
        reset_input(ctx);
        out
    }

    fn assert_file_dialog_defaults(dialog: &FileDialog, expected_file_name: &str) {
        assert_eq!(dialog.kind, FileDialogKind::SaveFile);
        assert_eq!(dialog.title.as_deref(), Some("导出错误信息"));
        assert_eq!(dialog.filters.len(), 1);
        assert_eq!(dialog.filters[0].name, "文本文件");
        assert_eq!(dialog.filters[0].extensions, vec!["txt".to_owned()]);
        let name = dialog.file_name.as_deref().expect("default file name");
        assert!(name.starts_with("HybridFileXfer-CPUI-error-"));
        assert!(name.ends_with(".txt"));
        assert_eq!(name.len(), "HybridFileXfer-CPUI-error-".len() + 15 + 4);
        if name == expected_file_name {
            return;
        }
        // 若点击与校验恰好跨秒，仍必须是合法的 UTC 时间戳文件名。
        let stamp = name
            .strip_prefix("HybridFileXfer-CPUI-error-")
            .and_then(|rest| rest.strip_suffix(".txt"))
            .expect("file name shape");
        assert_eq!(stamp.len(), 15);
        assert_eq!(&stamp[8..9], "-");
        assert!(stamp
            .bytes()
            .enumerate()
            .all(|(index, byte)| if index == 8 {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }));
    }

    #[test]
    fn report_new_records_utc_time_and_utc_export_file_name() {
        let report = ErrorReport::new(
            "类别甲",
            "完整摘要乙",
            vec!["细节丙".to_owned(), "细节丁".to_owned()],
        );
        assert_eq!(report.category, "类别甲");
        assert_eq!(report.summary, "完整摘要乙");
        assert_eq!(report.details, vec!["细节丙", "细节丁"]);
        assert!(report.app_info.is_empty());
        assert!(report.runtime_state.is_empty());
        assert!(report.recent_logs.is_empty());
        assert!(report.log_file_excerpt.is_empty());
        assert!(report.occurred_at.ends_with(" UTC"));
        assert_eq!(report.occurred_at.len(), "YYYY-MM-DD HH:MM:SS UTC".len());
        assert_eq!(&report.occurred_at[4..5], "-");
        assert_eq!(&report.occurred_at[10..11], " ");
        assert!(report.occurred_at.starts_with("20"));

        let name = report.export_file_name();
        let stamp = name
            .strip_prefix("HybridFileXfer-CPUI-error-")
            .and_then(|rest| rest.strip_suffix(".txt"))
            .expect("export file name shape");
        assert_eq!(stamp.len(), 15);
        assert_eq!(&stamp[8..9], "-");
        assert!(stamp
            .bytes()
            .enumerate()
            .all(|(index, byte)| if index == 8 {
                byte == b'-'
            } else {
                byte.is_ascii_digit()
            }));

        // 公历换算基准：1970-01-01、2000-01-01、2026-12-28。
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(10_957), (2000, 1, 1));
        assert_eq!(civil_from_days(20_815), (2026, 12, 28));
    }

    #[test]
    fn export_keeps_full_long_error_details_and_context_untruncated() {
        let report = sample_report();
        assert!(report.summary.chars().count() > 500);
        let export = report.render_export();

        assert!(export.contains(&report.category));
        assert!(export.contains(&report.summary));
        assert!(export.contains(LONG_SUMMARY_HEAD));
        assert!(export.contains(LONG_SUMMARY_TAIL));
        assert!(export.contains(DETAIL_TAIL));
        for detail in &report.details {
            assert!(export.contains(detail.as_str()), "missing detail: {detail}");
        }
        for line in &report.app_info {
            assert!(export.contains(line.as_str()), "missing app info: {line}");
        }
        for line in &report.runtime_state {
            assert!(export.contains(line.as_str()), "missing runtime: {line}");
        }
        for line in &report.recent_logs {
            assert!(export.contains(line.as_str()), "missing memory log: {line}");
        }
        for line in &report.log_file_excerpt {
            assert!(export.contains(line.as_str()), "missing file log: {line}");
        }
        assert!(export.contains(APP_MARKER));
        assert!(export.contains(RUNTIME_MARKER));
        assert!(export.contains(LOG_HEAD));
        assert!(export.contains(LOG_TAIL));
        assert!(export.contains(FILE_LOG_HEAD));
        assert!(export.contains(FILE_LOG_TAIL));
        assert!(!export.contains('…'), "export must not add ellipsis");
        assert!(!export.contains("已截断"));
        assert!(export.contains("错误报告"));
        for heading in [
            "错误摘要",
            "详细信息",
            "应用信息",
            "运行状态",
            "最近进程内日志",
            "隔离日志文件尾部",
        ] {
            assert!(export.contains(heading), "export missing heading {heading}");
        }
        let ending = export.lines().rev().find(|line| !line.is_empty()).unwrap();
        assert!(ending.contains("本机路径"));
        assert!(ending.contains("设备"));

        // 弹窗只取开头的关键错误并限长；完整长文仍只保存在导出中。
        let brief = report.brief_summary();
        assert!(brief.chars().count() <= BRIEF_SUMMARY_MAX_CHARS);
        assert!(brief.starts_with(LONG_SUMMARY_HEAD));
        assert!(brief.ends_with('…'));
        assert!(!brief.contains(LONG_SUMMARY_TAIL));
        assert!(!brief.contains('\n'));
        assert_eq!(report.brief_category(0), report.category);
        assert!(report.brief_category(2).contains("另有 2 条"));
    }

    #[test]
    fn empty_context_still_renders_all_sections_and_placeholders() {
        let report = ErrorReport::new("空上下文类别", "空上下文摘要", Vec::new());
        let export = report.render_export();
        assert!(export.contains("空上下文类别"));
        assert!(export.contains("空上下文摘要"));
        assert!(export.contains("（无补充详细信息）"));
        assert!(export.contains("（未提供应用信息）"));
        assert!(export.contains("（未提供运行状态）"));
        assert!(export.contains("（无最近进程内日志）"));
        assert!(export.contains("（无隔离日志文件内容，或尚未读取）"));
        for heading in [
            "错误摘要",
            "详细信息",
            "应用信息",
            "运行状态",
            "最近进程内日志",
            "隔离日志文件尾部",
        ] {
            assert!(export.contains(heading));
        }
        assert!(export.contains("本机路径"));
    }

    #[test]
    fn brief_text_collapses_whitespace_limits_length_and_falls_back_safely() {
        let long_category = "类别\n第一段  第二段".repeat(12);
        let long_summary = "关键错误：无法开始接收\n\n请检查路径  与权限".repeat(20);
        let detail = "详细诊断标记：仅导出可见".to_owned();
        let report = ErrorReport::new(
            long_category.clone(),
            long_summary.clone(),
            vec![detail.clone()],
        );

        let category = report.brief_category(0);
        assert!(category.chars().count() <= BRIEF_CATEGORY_MAX_CHARS);
        assert!(category.starts_with("类别 第一段 第二段"));
        assert!(category.ends_with('…'));
        assert!(!category.contains('\n'));
        assert!(report.brief_category(12345).chars().count() <= BRIEF_CATEGORY_MAX_CHARS);

        let summary = report.brief_summary();
        assert!(summary.chars().count() <= BRIEF_SUMMARY_MAX_CHARS);
        assert!(summary.starts_with("关键错误：无法开始接收 请检查路径 与权限"));
        assert!(summary.ends_with('…'));
        assert!(!summary.contains('\n'));
        assert!(
            !summary.contains("与权限 关键错误"),
            "no repeated long tail"
        );

        // 导出仍保留原始长文、换行与全部详情，不受弹窗摘要限长影响。
        let export = report.render_export();
        assert!(export.contains(&long_category));
        assert!(export.contains(&long_summary));
        assert!(export.contains(&detail));

        let empty = ErrorReport::new("  ", " \n\t ", Vec::new());
        assert_eq!(empty.brief_category(0), "错误信息");
        assert_eq!(empty.brief_category(1), "错误信息 · 另有 1 条");
        assert_eq!(empty.brief_summary(), "发生未知错误");
        assert_eq!(compact_for_brief("  ag  hx\n", 0), "ag hx");
    }

    #[test]
    fn dialog_queue_enqueues_keeps_current_bounds_queue_and_promotes_in_order() {
        let report = |number: u32| {
            ErrorReport::new(
                format!("类别-{number}"),
                format!("摘要-{number}"),
                vec![format!("细节-{number}")],
            )
        };
        let mut dialog = ErrorDialog::new();
        assert!(!dialog.has_active());
        assert!(dialog.active().is_none());
        assert_eq!(dialog.queued_len(), 0);
        dialog.close_active();
        assert!(!dialog.has_active());

        dialog.enqueue(report(0));
        dialog.enqueue(report(1));
        dialog.enqueue(report(2));
        assert!(dialog.has_active());
        assert_eq!(dialog.active().unwrap().summary, "摘要-0");
        assert_eq!(dialog.queued_len(), 2);
        dialog.close_active();
        assert_eq!(dialog.active().unwrap().summary, "摘要-1");
        assert_eq!(dialog.queued_len(), 1);
        dialog.close_active();
        assert_eq!(dialog.active().unwrap().summary, "摘要-2");
        assert_eq!(dialog.queued_len(), 0);
        dialog.close_active();
        assert!(!dialog.has_active());
        assert!(dialog.active().is_none());

        dialog.enqueue(report(100));
        dialog.enqueue(report(101));
        dialog.clear();
        assert!(!dialog.has_active());
        assert!(dialog.active().is_none());
        assert_eq!(dialog.queued_len(), 0);
        assert!(dialog.feedback_text().is_none());

        // 队列有界：只丢最旧的排队项，不丢当前项。
        dialog.enqueue(report(0));
        for number in 1..=40 {
            dialog.enqueue(report(number));
        }
        assert_eq!(dialog.active().unwrap().summary, "摘要-0");
        assert_eq!(dialog.queued_len(), ERROR_QUEUE_LIMIT);
        assert_eq!(dialog.queued_len(), 32);
        dialog.close_active();
        assert_eq!(dialog.active().unwrap().summary, "摘要-9");
        let mut closed = 1usize;
        while dialog.has_active() {
            let before = dialog.active().unwrap().summary.clone();
            dialog.close_active();
            closed += 1;
            if let Some(next) = dialog.active() {
                assert_ne!(next.summary, before);
            }
        }
        assert_eq!(closed, 1 + ERROR_QUEUE_LIMIT);
        assert_eq!(dialog.queued_len(), 0);
    }

    #[test]
    fn offscreen_shows_only_concise_key_error_without_logs_in_both_themes() {
        let report = sample_report();
        let expected_summary = report.brief_summary();
        for dark in [false, true] {
            let (mut ctx, mut target, mut app) = setup(report.clone(), dark);
            let out = ctx.frame(&mut target, &mut app);
            assert_eq!(out.title.as_deref(), Some(ERROR_WINDOW_TITLE));
            let text = accessible_text(&ctx);
            assert!(text.contains(&report.brief_category(0)));
            assert!(text.contains(&expected_summary));
            assert!(text.contains('…'));
            assert!(!text.contains(LONG_SUMMARY_TAIL));
            assert!(!text.contains(DETAIL_TAIL));
            for detail in &report.details {
                assert!(
                    !text.contains(detail.as_str()),
                    "dark={dark}: details must stay out of the popup"
                );
            }
            for line in &report.app_info {
                assert!(
                    !text.contains(line.as_str()),
                    "dark={dark}: app info must stay out of the popup"
                );
            }
            for line in &report.runtime_state {
                assert!(
                    !text.contains(line.as_str()),
                    "dark={dark}: runtime must stay out"
                );
            }
            for line in &report.recent_logs {
                assert!(
                    !text.contains(line.as_str()),
                    "dark={dark}: memory logs must stay out of the popup"
                );
            }
            for line in &report.log_file_excerpt {
                assert!(
                    !text.contains(line.as_str()),
                    "dark={dark}: file logs must stay out of the popup"
                );
            }
            for forbidden in [
                "错误信息预览",
                "应用信息",
                "运行状态",
                "详细信息",
                "日志",
                "导出内容包含",
                "窗口不会自动关闭",
                "仍保留",
            ] {
                assert!(
                    !text.contains(forbidden),
                    "dark={dark}: popup must not contain verbose/log text {forbidden:?}"
                );
            }
            assert!(BRIEF_CATEGORY_LINES + BRIEF_SUMMARY_LINES + BRIEF_FEEDBACK_LINES <= 5);
            assert_eq!(BRIEF_CATEGORY_LINES, 1);
            assert_eq!(BRIEF_SUMMARY_LINES, 3);
            assert_eq!(BRIEF_FEEDBACK_LINES, 1);
            let names: Vec<String> = buttons(&ctx).into_iter().map(|(name, _, _)| name).collect();
            assert_eq!(
                names,
                vec![EXPORT_BUTTON_LABEL, CLOSE_BUTTON_LABEL],
                "dark={dark}: button order"
            );
            for (name, x, y) in buttons(&ctx) {
                assert!(
                    x > 0.0 && x < ERROR_WINDOW_SIZE.0 && y > 0.0 && y < ERROR_WINDOW_SIZE.1,
                    "dark={dark}: button {name} must be inside the window at ({x}, {y})"
                );
            }
            assert!(app.actions.is_empty());
            assert!(app.dialog.active().is_some());
        }
    }

    #[test]
    fn offscreen_without_logs_still_shows_only_key_error_and_controls() {
        let report = ErrorReport::new("空摘要类别", "操作未完成，请重试", Vec::new());
        let (mut ctx, mut target, mut app) = setup(report, true);
        let out = ctx.frame(&mut target, &mut app);
        assert_eq!(out.title.as_deref(), Some(ERROR_WINDOW_TITLE));
        let text = accessible_text(&ctx);
        assert!(text.contains("空摘要类别"));
        assert!(text.contains("操作未完成，请重试"));
        for forbidden in [
            "（无最近进程内日志）",
            "（无隔离日志文件内容，或尚未读取）",
            "（无补充详细信息）",
            "（未提供应用信息）",
            "（未提供运行状态）",
            "日志",
            "导出失败",
            "已导出",
            "请选择保存位置",
        ] {
            assert!(!text.contains(forbidden), "unexpected text: {forbidden}");
        }
        let names: Vec<String> = buttons(&ctx).into_iter().map(|(name, _, _)| name).collect();
        assert_eq!(names, vec![EXPORT_BUTTON_LABEL, CLOSE_BUTTON_LABEL]);
        assert!(app.actions.is_empty());
    }

    #[test]
    fn offscreen_close_button_escape_and_enter_report_close_only_after_release() {
        // 点击“关闭”：按下帧不报告，释放帧报告一次 Close；报告在宿主 close_active 前仍保留。
        let (mut ctx, mut target, mut app) = setup(sample_report(), false);
        ctx.frame(&mut target, &mut app);
        let out = click(&mut ctx, &mut target, &mut app, CLOSE_BUTTON_LABEL);
        assert!(out.file_dialog.is_none());
        assert_eq!(app.actions, vec![ErrorAction::Close]);
        assert!(app.dialog.has_active());
        // 普通后续帧不会重复报告旧动作。
        let follow = ctx.frame(&mut target, &mut app);
        assert!(follow.file_dialog.is_none());
        assert_eq!(app.actions, vec![ErrorAction::Close]);

        // Escape 返回 Close。
        let (mut ctx, mut target, mut app) = setup(sample_report(), false);
        ctx.frame(&mut target, &mut app);
        let out = press_key(&mut ctx, &mut target, &mut app, Key::Escape);
        assert!(out.file_dialog.is_none());
        assert_eq!(app.actions, vec![ErrorAction::Close]);

        // 默认焦点在“关闭”：盲按 Enter 或 Space 只返回 Close，不会打开导出或改报告。
        for key in [Key::Enter, Key::Space] {
            let (mut ctx, mut target, mut app) = setup(sample_report(), true);
            ctx.frame(&mut target, &mut app);
            let out = press_key(&mut ctx, &mut target, &mut app, key);
            assert!(out.file_dialog.is_none());
            assert_eq!(app.actions, vec![ErrorAction::Close]);
            assert!(app.dialog.has_active());
        }
    }

    #[test]
    fn offscreen_export_click_and_tab_enter_open_save_dialog_without_closing() {
        for use_keyboard in [false, true] {
            let report = sample_report();
            let expected_name_prefix = "HybridFileXfer-CPUI-error-";
            let (mut ctx, mut target, mut app) = setup(report.clone(), false);
            ctx.frame(&mut target, &mut app);
            let out = if use_keyboard {
                let tab = press_key(&mut ctx, &mut target, &mut app, Key::Tab);
                assert!(tab.file_dialog.is_none());
                assert!(app.actions.is_empty(), "Tab only moves focus");
                press_key(&mut ctx, &mut target, &mut app, Key::Enter)
            } else {
                click(&mut ctx, &mut target, &mut app, EXPORT_BUTTON_LABEL)
            };
            assert!(app.actions.is_empty(), "export must not close the window");
            assert!(app.dialog.has_active(), "export must keep the report");
            let (_, dialog) = out
                .file_dialog
                .expect("export click must request CPUI save dialog");
            assert_file_dialog_defaults(&dialog, &report.export_file_name());
            let name = dialog.file_name.as_deref().unwrap();
            assert!(name.starts_with(expected_name_prefix));
            let text = accessible_text(&ctx);
            assert!(
                text.contains("请选择保存位置") || text.contains("导出"),
                "feedback visible"
            );
            // 导出对话框请求只是请求；没有用户选择路径之前不写任何文件、不改变报告。
            assert_eq!(app.dialog.active().unwrap(), &report);
            // 后续帧仍可点击“关闭”。
            let close = click(&mut ctx, &mut target, &mut app, CLOSE_BUTTON_LABEL);
            assert!(close.file_dialog.is_none());
            assert_eq!(app.actions, vec![ErrorAction::Close]);
        }
    }

    #[test]
    fn save_dialog_chosen_path_writes_full_export_and_keeps_report_open() {
        let report = sample_report();
        let export_text = report.render_export();
        let (mut ctx, mut target, mut app) = setup(report.clone(), false);
        ctx.frame(&mut target, &mut app);
        let out = click(&mut ctx, &mut target, &mut app, EXPORT_BUTTON_LABEL);
        let (id, _) = out.file_dialog.expect("save dialog requested");

        let temp = TempFile::new("chosen");
        reset_input(&mut ctx);
        ctx.input.file_dialog = Some((id, vec![temp.path().to_path_buf()]));
        let frame = ctx.frame(&mut target, &mut app);
        reset_input(&mut ctx);
        assert!(frame.file_dialog.is_none());
        assert!(app.actions.is_empty(), "export success must not close");
        assert!(app.dialog.has_active(), "export success must keep report");
        assert_eq!(app.dialog.active().unwrap(), &report);

        let bytes = fs::read(temp.path()).expect("export file written");
        assert!(bytes.starts_with(UTF8_BOM), "UTF-8 BOM for Notepad");
        assert_eq!(&bytes[UTF8_BOM.len()..], export_text.as_bytes());
        let content = String::from_utf8(bytes[UTF8_BOM.len()..].to_vec()).expect("UTF-8");
        assert_eq!(content, export_text);
        assert!(content.contains(LONG_SUMMARY_HEAD));
        assert!(content.contains(LONG_SUMMARY_TAIL));
        assert!(content.contains(DETAIL_TAIL));
        assert!(content.contains(APP_MARKER));
        assert!(content.contains(RUNTIME_MARKER));
        assert!(content.contains(LOG_TAIL));
        assert!(content.contains(FILE_LOG_TAIL));

        assert_eq!(app.dialog.feedback_text(), Some("已导出"));
        let text = accessible_text(&ctx);
        assert!(
            text.contains("已导出"),
            "short success feedback must be visible"
        );
        assert!(!text.contains(&temp.path().display().to_string()));
        assert!(!text.contains(LOG_TAIL));
        assert!(!text.contains(FILE_LOG_TAIL));
    }

    #[test]
    fn save_dialog_cancel_is_not_an_error_and_unavailable_allows_retry() {
        // 取消：不报错、不写文件、保留报告。
        let report = sample_report();
        let (mut ctx, mut target, mut app) = setup(report.clone(), false);
        ctx.frame(&mut target, &mut app);
        let out = click(&mut ctx, &mut target, &mut app, EXPORT_BUTTON_LABEL);
        let (id, _) = out.file_dialog.expect("save dialog requested");
        reset_input(&mut ctx);
        ctx.input.file_dialog = Some((id, Vec::new()));
        ctx.frame(&mut target, &mut app);
        reset_input(&mut ctx);
        assert!(app.actions.is_empty());
        assert_eq!(app.dialog.active().unwrap(), &report);
        assert!(
            app.dialog.feedback_text().is_none(),
            "cancel shows no error"
        );
        let text = accessible_text(&ctx);
        assert!(!text.contains("导出失败"));
        assert!(!text.contains("请选择保存位置"));
        assert!(!text.contains("导出内容包含"));

        // 系统保存对话框不可用：窗口内显示中文失败信息，保留报告，可重试。
        let out = click(&mut ctx, &mut target, &mut app, EXPORT_BUTTON_LABEL);
        let (id, _) = out.file_dialog.expect("save dialog requested again");
        reset_input(&mut ctx);
        ctx.input.file_dialog_unavailable = Some(id);
        ctx.frame(&mut target, &mut app);
        reset_input(&mut ctx);
        assert!(app.actions.is_empty());
        assert_eq!(app.dialog.active().unwrap(), &report);
        let feedback = app
            .dialog
            .feedback_text()
            .expect("failure feedback")
            .to_owned();
        assert_eq!(feedback, "无法打开保存位置，导出失败");
        let text = accessible_text(&ctx);
        assert!(text.contains(&feedback));
        assert!(buttons(&ctx)
            .iter()
            .any(|(name, _, _)| name == EXPORT_BUTTON_LABEL));

        // 重试：再次点击导出并在同一对话框键上返回有效路径，成功写入并更新反馈。
        let out = click(&mut ctx, &mut target, &mut app, EXPORT_BUTTON_LABEL);
        let (id, _) = out.file_dialog.expect("retry opens save dialog");
        let temp = TempFile::new("retry");
        reset_input(&mut ctx);
        ctx.input.file_dialog = Some((id, vec![temp.path().to_path_buf()]));
        ctx.frame(&mut target, &mut app);
        reset_input(&mut ctx);
        assert!(app.actions.is_empty());
        assert_eq!(app.dialog.active().unwrap(), &report);
        let bytes = fs::read(temp.path()).expect("retry file written");
        assert!(bytes.starts_with(UTF8_BOM));
        assert_eq!(&bytes[UTF8_BOM.len()..], report.render_export().as_bytes());
        let feedback = app
            .dialog
            .feedback_text()
            .expect("success feedback")
            .to_owned();
        assert_eq!(feedback, "已导出");
        assert!(!feedback.contains(&temp.path().display().to_string()));
        assert!(accessible_text(&ctx).contains(&feedback));
    }

    #[test]
    fn export_current_to_writes_exact_full_content_and_reports_readable_failures() {
        let mut dialog = ErrorDialog::new();
        let temp = TempFile::new("direct");
        let missing = dialog.export_current_to(temp.path()).unwrap_err();
        assert!(missing.contains("没有可导出"));
        assert!(
            !temp.path().exists(),
            "no file when there is no active report"
        );

        let report = sample_report();
        let export_text = report.render_export();
        dialog.enqueue(report.clone());
        dialog
            .export_current_to(temp.path())
            .expect("write succeeds");
        let bytes = fs::read(temp.path()).expect("file exists");
        assert!(bytes.starts_with(UTF8_BOM));
        assert_eq!(&bytes[UTF8_BOM.len()..], export_text.as_bytes());
        assert_eq!(dialog.feedback_text(), Some("已导出"));
        assert_eq!(
            dialog.active().unwrap(),
            &report,
            "export must not mutate report"
        );

        // 路径所在目录不存在：返回中文可读失败，保留报告与反馈，可重试。
        let missing_dir = std::env::temp_dir().join(unique_token("missing-dir"));
        assert!(!missing_dir.exists());
        let bad_path = missing_dir.join("report.txt");
        let error = dialog.export_current_to(&bad_path).unwrap_err();
        assert!(error.contains("导出失败"));
        assert!(error.contains("无法写入"));
        assert!(error.contains("仍保留"));
        assert!(error.contains(&bad_path.display().to_string()));
        assert_eq!(dialog.active().unwrap(), &report);
        assert_eq!(dialog.active().unwrap().render_export(), export_text);
        assert_eq!(dialog.feedback_text(), Some("导出失败，请检查保存位置"));
        assert!(!bad_path.exists());

        // 失败后重试到有效路径成功。
        let retry = TempFile::new("direct-retry");
        dialog
            .export_current_to(retry.path())
            .expect("retry succeeds");
        assert_eq!(dialog.feedback_text(), Some("已导出"));
        assert_eq!(
            &fs::read(retry.path()).unwrap()[UTF8_BOM.len()..],
            export_text.as_bytes()
        );

        // 导出对话框构造参数单独校验。
        let file_name = report.export_file_name();
        let file_dialog = export_file_dialog(&file_name);
        assert_eq!(file_dialog.kind, FileDialogKind::SaveFile);
        assert_eq!(file_dialog.title.as_deref(), Some("导出错误信息"));
        assert_eq!(file_dialog.file_name.as_deref(), Some(file_name.as_str()));
        assert_eq!(file_dialog.filters.len(), 1);
        assert_eq!(file_dialog.filters[0].name, "文本文件");
        assert_eq!(file_dialog.filters[0].extensions, vec!["txt".to_owned()]);
    }

    #[test]
    fn window_constants_are_stable_and_inside_expected_bounds() {
        assert_eq!(error_window(), Window::named("isolated-pilot-error-dialog"));
        assert_eq!(error_window(), error_window());
        assert_ne!(error_window(), Window::MAIN);
        assert_eq!(ERROR_WINDOW_TITLE, "错误信息 · CPUI 试用");
        assert_eq!(ERROR_WINDOW_SIZE, (480.0, 176.0));
        assert_eq!(
            BRIEF_CATEGORY_LINES + BRIEF_SUMMARY_LINES + BRIEF_FEEDBACK_LINES,
            5
        );
        assert_eq!(EXPORT_BUTTON_LABEL, "导出错误信息");
        assert_eq!(CLOSE_BUTTON_LABEL, "关闭");
    }
}
