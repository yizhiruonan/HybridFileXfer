//! “关闭发送进度窗口？”确认视图：纯 CPUI 视图，只绘制并报告本帧用户意图。
//!
//! 活动发送进度窗的标题栏关闭不再直接隐藏。宿主先绑定一次性的关闭询问，
//! 再把本确认窗显示在进度窗之上：
//! * “后台继续传输”：仅隐藏进度窗，让真实发送继续在后台进行；若暂停正是该
//!   进度窗自己发起的，旧规则要求先恢复发送再隐藏，文案与模型都会区分。
//! * “取消传输…”：不直接取消，只转入现有的独立取消确认（保留进度 / 不保留，
//!   删掉 / 继续发送），由现有一次性闸门提交至多一次控制调用。
//! * Escape / 标题栏关闭：返回进度窗，什么都不改变（不隐藏、不暂停、不取消）。
//!
//! 本视图不读全局状态、不调用控制层、不删除文件，也不保存“已提交”标记。

use cpui::accesskit::Role;
use cpui::{Align, Color, Key, Response, Style, Ui, Widget};

use super::cancel::CancelTheme;

pub(super) const WINDOW_WIDTH: f32 = 424.0;
pub(super) const WINDOW_HEIGHT: f32 = 172.0;

/// 确认框里“后台”这一侧实际会发生什么。由纯模型根据真实暂停状态和归属给出。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendCloseBackground {
    /// 传输正在运行：隐藏窗口不影响发送。
    ContinueRunning,
    /// 真实暂停且正是这个进度窗发起的：确认后先恢复发送再隐藏。
    ResumeOwnedPause,
    /// 真实暂停但不是本窗口拥有（例如手机/远端发起）：只隐藏，保持暂停。
    KeepPaused,
}

/// 纯模型接受的关闭询问决定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendCloseDecision {
    CancelTransfer,
    ContinueInBackground,
}

/// 视图一帧内报告的用户意图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendCloseUi {
    CancelTransfer,
    ContinueInBackground,
    /// Escape：回到进度窗，不隐藏也不取消。
    ReturnToProgress,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CopyText {
    title: &'static str,
    question: &'static str,
    body: &'static str,
    hint: &'static str,
    cancel_label: &'static str,
    background_label: &'static str,
}

pub(super) const CANCEL_LABEL: &str = "取消传输…";
pub(super) const BACKGROUND_LABEL: &str = "后台继续传输";
pub(super) const KEEP_PAUSED_LABEL: &str = "隐藏（保持暂停）";
pub(super) const QUESTION: &str = "取消传输，还是让它在后台继续？";
pub(super) const KEEP_PAUSED_QUESTION: &str = "取消传输，还是隐藏窗口并保持暂停？";

fn copy_for(background: SendCloseBackground, cancel_available: bool) -> CopyText {
    let (question, body, background_label) = match background {
        SendCloseBackground::ContinueRunning => (
            QUESTION,
            "发送仍在进行。选择后台继续只关闭进度窗口，传输不受影响。",
            BACKGROUND_LABEL,
        ),
        SendCloseBackground::ResumeOwnedPause => (
            QUESTION,
            "当前暂停由本进度窗发起。后台继续会先恢复发送，再关闭进度窗口。",
            BACKGROUND_LABEL,
        ),
        SendCloseBackground::KeepPaused => (
            KEEP_PAUSED_QUESTION,
            "当前处于暂停。隐藏进度窗口只会关闭此窗，不会自动继续发送。",
            KEEP_PAUSED_LABEL,
        ),
    };
    // 取消暂时不可用的原因可能是核心此前未受理，也可能是并发接收等瞬时状态；
    // 这里只陈述结果，不把原因武断归为“未获受理”。
    let hint = if cancel_available {
        "取消传输还会确认手机已收部分的处理方式；电脑上的源文件不会删除。"
    } else {
        "现在无法取消传输；只能先隐藏进度窗口，电脑上的源文件不会受影响。"
    };
    CopyText {
        title: "关闭进度窗口",
        question,
        body,
        hint,
        cancel_label: CANCEL_LABEL,
        background_label,
    }
}

// 与 cancel.rs 的 CancelAskWindow 同一套 NativeButton / 留白基准。
const DIALOG_PADDING: i32 = 16;
const DIALOG_SPACING: i32 = 8;
const TEXT_SIZE: i32 = 12;
const TEXT_LINE_HEIGHT: i32 = 14;
const BODY_WIDTH: f32 = 388.0;
const ACTION_ROW_HEIGHT: f32 = 26.0;
const CANCEL_WIDTH: f32 = 104.0;
const BACKGROUND_WIDTH: f32 = 128.0;
const BUTTON_RADIUS: f32 = 5.0;
const BUTTON_BORDER: f32 = 1.0;
const FOCUS_KEY: &str = "cpui-send-close-ask-focus";

/// 键盘焦点：默认在“后台继续传输”（安全、不取消）；Tab 在两颗可用按钮间循环。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Cancel,
    Background,
}

fn cycle_focus(current: Focus, backwards: bool, cancel_available: bool) -> Focus {
    if !cancel_available {
        return Focus::Background;
    }
    match (current, backwards) {
        (Focus::Background, false) => Focus::Cancel,
        (Focus::Cancel, false) => Focus::Background,
        (Focus::Background, true) => Focus::Cancel,
        (Focus::Cancel, true) => Focus::Background,
    }
}

/// 绘制“关闭进度窗口？”确认框并返回本帧用户意图。
///
/// `background` 决定后台选项的准确含义与文案；`cancel_available == false` 时
/// “取消传输…”保留可见但置灰且不可点击（例如本轮取消已被核心拒绝），
/// 只允许后台选项或返回/Escape。Escape 优先于同帧按钮激活，恒为返回进度窗。
pub(super) fn show(
    ui: &mut Ui<'_>,
    theme: &CancelTheme,
    background: SendCloseBackground,
    cancel_available: bool,
) -> Option<SendCloseUi> {
    let text = copy_for(background, cancel_available);
    ui.set_title(text.title);

    let tab = ui.key_pressed(Key::Tab);
    let backwards = ui.input().shift;
    let focus = ui.local_mut(
        FOCUS_KEY,
        || Focus::Background,
        |focused| {
            if tab {
                *focused = cycle_focus(*focused, backwards, cancel_available);
            }
            if !cancel_available {
                *focused = Focus::Background;
            }
            *focused
        },
    );

    let mut clicked: Option<SendCloseUi> = None;
    ui.container(
        Style::column()
            .fill()
            .p(DIALOG_PADDING)
            .gap(DIALOG_SPACING)
            .bg(theme.dialog_background),
    )
    .children(|ui| {
        ui.text(text.question)
            .text_size(TEXT_SIZE)
            .line_height(TEXT_LINE_HEIGHT)
            .font_normal()
            .text_color(theme.text)
            .w_fill();
        ui.text(text.body)
            .text_size(TEXT_SIZE)
            .line_height(TEXT_LINE_HEIGHT)
            .font_normal()
            .text_color(theme.secondary_text)
            .w(BODY_WIDTH);
        ui.text(text.hint)
            .text_size(TEXT_SIZE)
            .line_height(TEXT_LINE_HEIGHT)
            .font_normal()
            .text_color(theme.tertiary_text)
            .w_fill();
        ui.spacer();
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
                text.cancel_label,
                CANCEL_WIDTH,
                focus == Focus::Cancel,
                cancel_available,
                theme,
            ) {
                clicked = Some(SendCloseUi::CancelTransfer);
            }
            if native_button(
                ui,
                text.background_label,
                BACKGROUND_WIDTH,
                focus == Focus::Background,
                true,
                theme,
            ) {
                clicked = Some(SendCloseUi::ContinueInBackground);
            }
        });
    });

    let escape = ui.key_pressed(Key::Escape);
    let activate = ui.key_pressed(Key::Enter) || ui.key_pressed(Key::Space);
    if escape {
        Some(SendCloseUi::ReturnToProgress)
    } else if let Some(choice) = clicked {
        Some(choice)
    } else if activate {
        Some(match focus {
            Focus::Cancel if cancel_available => SendCloseUi::CancelTransfer,
            _ => SendCloseUi::ContinueInBackground,
        })
    } else {
        None
    }
}

// 与 cancel.rs 的 NativeButton 同款：26 高、1px 外圈圆角 5、12px 常规居中字、真实单击释放。
// 置灰状态不响应悬停/点击，也不参与键盘焦点。
fn native_button(
    ui: &mut Ui<'_>,
    label: &'static str,
    width: f32,
    focused: bool,
    enabled: bool,
    theme: &CancelTheme,
) -> bool {
    let clicked = ui
        .add(NativeButtonSpec {
            label,
            width,
            focused: focused && enabled,
            enabled,
            theme: *theme,
        })
        .aria_role(Role::Button)
        .aria_label(label)
        .clicked();
    enabled && clicked
}

struct NativeButtonSpec {
    label: &'static str,
    width: f32,
    focused: bool,
    enabled: bool,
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
        let style = Style::row()
            .size(self.width, ACTION_ROW_HEIGHT)
            .rounded(BUTTON_RADIUS)
            .bg(theme.button_fill)
            .border(BUTTON_BORDER, border);
        let (_, response) = ui
            .container(style)
            .hover(|style| {
                if self.enabled {
                    style.bg(theme.button_fill_hover)
                } else {
                    style
                }
            })
            .children_with_response(|ui| {
                let color: Color = if self.enabled {
                    theme.text
                } else {
                    theme.tertiary_text
                };
                ui.text(self.label)
                    .text_size(TEXT_SIZE)
                    .line_height(TEXT_LINE_HEIGHT)
                    .font_normal()
                    .text_color(color)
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

    struct Harness {
        theme: CancelTheme,
        background: SendCloseBackground,
        cancel_available: bool,
        open: bool,
        reports: Vec<SendCloseUi>,
        submissions: Vec<SendCloseUi>,
    }

    impl Harness {
        fn new(background: SendCloseBackground, cancel_available: bool) -> Self {
            Self {
                theme: CancelTheme::light(),
                background,
                cancel_available,
                open: true,
                reports: Vec::new(),
                submissions: Vec::new(),
            }
        }
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if !self.open {
                return;
            }
            if let Some(choice) = show(ui, &self.theme, self.background, self.cancel_available) {
                self.reports.push(choice);
                if self.submissions.is_empty() {
                    self.submissions.push(choice);
                }
                // 正式宿主收到任何返回结果都会关闭本确认窗。
                self.open = false;
            }
        }
    }

    fn setup(
        background: SendCloseBackground,
        cancel_available: bool,
    ) -> (Context, Offscreen, Harness) {
        let target = Offscreen::new(WINDOW_WIDTH, WINDOW_HEIGHT, 1.0)
            .expect("CPUI Offscreen needs a usable system font");
        let ctx = Context::new(CpuiTheme::light());
        (ctx, target, Harness::new(background, cancel_available))
    }

    fn reset_input(ctx: &mut Context) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        ctx.input.secondary = false;
        ctx.input.keys.clear();
        ctx.input.shift = false;
    }

    fn press_key(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, key: Key) {
        reset_input(ctx);
        ctx.input.keys.push(key);
        ctx.frame(target, app);
        reset_input(ctx);
    }

    fn buttons(ctx: &Context) -> Vec<(String, f32, f32)> {
        let mut out = Vec::new();
        for (_, node) in &ctx.accessibility().nodes {
            if node.role() == Role::Button {
                let label = node.label().expect("named button").to_owned();
                let b = node.bounds().expect("button bounds");
                out.push((
                    label,
                    ((b.x0 + b.x1) / 2.0) as f32,
                    ((b.y0 + b.y1) / 2.0) as f32,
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

    fn labels(ctx: &Context) -> Vec<String> {
        ctx.accessibility()
            .nodes
            .iter()
            .filter(|(_, node)| node.role() == Role::Label)
            .filter_map(|(_, node)| node.label().or_else(|| node.value()).map(str::to_owned))
            .collect()
    }

    /// 真实按下并在同一按钮上释放：按下帧不得报告；释放帧恰报一次；随后关闭。
    fn click(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut Harness,
        label: &str,
        want: Option<SendCloseUi>,
    ) {
        reset_input(ctx);
        let at = button_center(ctx, label);
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(target, app);
        assert!(
            app.reports.is_empty(),
            "press alone must not report: {label}"
        );
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(target, app);
        reset_input(ctx);
        if let Some(want) = want {
            assert_eq!(
                app.reports,
                vec![want],
                "release on {label} reports exactly once"
            );
            assert_eq!(app.submissions, vec![want]);
        } else {
            assert!(
                app.reports.is_empty(),
                "disabled control must not report: {label}"
            );
            assert!(app.submissions.is_empty());
        }
        ctx.frame(target, app);
        assert!(
            app.reports.len() <= 1,
            "closed dialog never repeats a report"
        );
    }

    #[test]
    fn r25_running_close_ask_offers_both_choices_with_safe_background_default() {
        let (mut ctx, mut target, mut app) = setup(SendCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        let names: Vec<String> = buttons(&ctx).into_iter().map(|(n, _, _)| n).collect();
        assert_eq!(names, vec![CANCEL_LABEL, BACKGROUND_LABEL]);
        let text = labels(&ctx).join("\n");
        assert!(text.contains(QUESTION));
        assert!(text.contains("只关闭进度窗口"));
        assert!(text.contains("传输不受影响"));
        assert!(text.contains("电脑上的源文件不会删除"));
        assert!(!text.contains("已暂停"));
        // 盲按 Enter / Space 是安全的“后台继续传输”，绝不取消。
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![SendCloseUi::ContinueInBackground]);
        assert_eq!(app.submissions, vec![SendCloseUi::ContinueInBackground]);
        assert!(!app.open);
    }

    #[test]
    fn r25_escape_and_background_button_return_or_hide_but_never_cancel() {
        // Escape 优先返回进度窗。
        let (mut ctx, mut target, mut app) = setup(SendCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        press_key(&mut ctx, &mut target, &mut app, Key::Escape);
        assert_eq!(app.reports, vec![SendCloseUi::ReturnToProgress]);
        assert!(app.submissions.len() == 1);
        assert!(!app.open);

        // 鼠标按下释放“后台继续传输”，只报告后台选择。
        let (mut ctx, mut target, mut app) = setup(SendCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        click(
            &mut ctx,
            &mut target,
            &mut app,
            BACKGROUND_LABEL,
            Some(SendCloseUi::ContinueInBackground),
        );
        assert_eq!(app.reports, vec![SendCloseUi::ContinueInBackground]);
        assert!(!app.open);
    }

    #[test]
    fn r25_tab_then_enter_or_click_reaches_cancel_only_when_available() {
        let (mut ctx, mut target, mut app) = setup(SendCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        press_key(&mut ctx, &mut target, &mut app, Key::Tab);
        assert!(app.reports.is_empty(), "Tab only moves focus");
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![SendCloseUi::CancelTransfer]);
        assert_eq!(app.submissions, vec![SendCloseUi::CancelTransfer]);
        assert!(!app.open);

        let (mut ctx, mut target, mut app) = setup(SendCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        click(
            &mut ctx,
            &mut target,
            &mut app,
            CANCEL_LABEL,
            Some(SendCloseUi::CancelTransfer),
        );
        assert_eq!(app.reports, vec![SendCloseUi::CancelTransfer]);
        assert!(!app.open);
    }

    #[test]
    fn r25_pressed_without_release_drag_away_or_right_click_never_reports() {
        let (mut ctx, mut target, mut app) = setup(SendCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        let cancel = button_center(&ctx, CANCEL_LABEL);
        let background = button_center(&ctx, BACKGROUND_LABEL);
        // 按住取消按钮但未释放。
        reset_input(&mut ctx);
        ctx.input.pointer = Some(cancel);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());
        // 拖到后台按钮再释放：不是同一按钮上的完成单击，两选都不报告。
        ctx.input.pointer = Some(background);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());
        reset_input(&mut ctx);
        // 右键在取消按钮上不报告。
        ctx.input.pointer = Some(cancel);
        ctx.input.secondary = true;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());
        assert!(app.open, "no choice yet keeps the confirmation open");
        reset_input(&mut ctx);
        ctx.frame(&mut target, &mut app);
        assert!(
            app.reports.is_empty(),
            "plain frame after release never reports"
        );
    }

    #[test]
    fn r25_paused_modes_explain_owned_resume_and_remote_keep_paused() {
        let (mut ctx, mut target, mut app) = setup(SendCloseBackground::ResumeOwnedPause, true);
        ctx.frame(&mut target, &mut app);
        let text = labels(&ctx).join("\n");
        assert!(text.contains("当前暂停由本进度窗发起"));
        assert!(text.contains("先恢复发送，再关闭进度窗口"));
        assert!(buttons(&ctx).iter().any(|(n, _, _)| n == BACKGROUND_LABEL));
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![SendCloseUi::ContinueInBackground]);

        let (mut ctx, mut target, mut app) = setup(SendCloseBackground::KeepPaused, true);
        ctx.frame(&mut target, &mut app);
        let text = labels(&ctx).join("\n");
        assert!(text.contains(KEEP_PAUSED_QUESTION));
        assert!(
            !text.contains(QUESTION),
            "question matches the paused background meaning"
        );
        assert!(text.contains("当前处于暂停。隐藏进度窗口只会关闭此窗，不会自动继续发送"));
        let names: Vec<String> = buttons(&ctx).into_iter().map(|(n, _, _)| n).collect();
        assert_eq!(names, vec![CANCEL_LABEL, KEEP_PAUSED_LABEL]);
        assert!(!names.iter().any(|n| n == BACKGROUND_LABEL));
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![SendCloseUi::ContinueInBackground]);
    }

    #[test]
    fn r25_unavailable_cancel_is_grey_non_activating_and_only_background_returns() {
        // Enter 仍是后台。
        let (mut ctx, mut target, mut app) = setup(SendCloseBackground::ContinueRunning, false);
        ctx.frame(&mut target, &mut app);
        let text = labels(&ctx).join("\n");
        assert!(text.contains("现在无法取消传输"));
        assert!(text.contains("电脑上的源文件不会受影响"));
        assert!(
            !text.contains("未获受理"),
            "copy must not invent a core refusal"
        );
        press_key(&mut ctx, &mut target, &mut app, Key::Tab);
        assert!(app.reports.is_empty());
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![SendCloseUi::ContinueInBackground]);

        // 点击置灰取消按钮不产生任何意图。
        let (mut ctx, mut target, mut app) = setup(SendCloseBackground::ContinueRunning, false);
        ctx.frame(&mut target, &mut app);
        click(&mut ctx, &mut target, &mut app, CANCEL_LABEL, None);
        assert!(app.open, "disabled cancel click leaves the dialog open");
        assert!(app.reports.is_empty() && app.submissions.is_empty());
        // Escape 仍可返回。
        press_key(&mut ctx, &mut target, &mut app, Key::Escape);
        assert_eq!(app.reports, vec![SendCloseUi::ReturnToProgress]);
    }
}
