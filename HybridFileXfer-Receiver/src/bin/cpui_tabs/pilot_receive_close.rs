//! “关闭接收进度窗口？”确认视图：纯 CPUI 视图，只绘制并报告本帧用户意图。
//!
//! 手机发起、电脑接收的实时进度窗（以及电脑端手动接收）与发送方向共用
//! `TransferView`，但关闭确认是独立的接收方向：
//! * “后台继续接收”：只隐藏本进度窗；若当前暂停且这是最后一个活动接收窗，
//!   沿用旧规则先恢复接收再隐藏；若还有其它活动窗维持暂停（它们仍可继续）。
//! * “取消接收…”：不直接取消，只转入既有独立取消确认（保留进度 / 不保留，
//!   删掉 / 继续接收）；该确认仍由核心自动暂停与一次性票据守卫提交至多一次。
//! * Escape / 标题栏关闭确认窗自身：返回进度窗，什么都不改变。
//!
//! 视图不读全局状态、不调用控制层、不删除文件、不保存“已提交”标记。

use cpui::accesskit::Role;
use cpui::{Align, Key, Response, Style, Ui, Widget};

use super::cancel::CancelTheme;

pub(super) const WINDOW_WIDTH: f32 = 424.0;
pub(super) const WINDOW_HEIGHT: f32 = 172.0;

/// 确认框里“后台”这一侧实际会发生什么。由真实暂停状态与是否最后活动接收窗决定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReceiveCloseBackground {
    /// 接收正在运行：隐藏窗口不影响接收。
    ContinueRunning,
    /// 当前暂停且这是最后一个活动接收窗：确认后先恢复接收再隐藏。
    ResumeBeforeHide,
    /// 当前暂停但仍有其它活动接收窗：只隐藏本窗，保持暂停；别处仍有“继续”。
    KeepPaused,
}

/// 纯模型接受的关闭询问决定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReceiveCloseDecision {
    CancelReceive,
    ContinueInBackground,
}

/// 视图一帧内报告的用户意图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReceiveCloseUi {
    CancelReceive,
    ContinueInBackground,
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

pub(super) const CANCEL_LABEL: &str = "取消接收…";
pub(super) const BACKGROUND_LABEL: &str = "后台继续接收";
pub(super) const KEEP_PAUSED_LABEL: &str = "隐藏（保持暂停）";
pub(super) const QUESTION: &str = "取消接收，还是让它在后台继续？";
pub(super) const KEEP_PAUSED_QUESTION: &str = "取消接收，还是隐藏窗口并保持暂停？";

fn copy_for(background: ReceiveCloseBackground, cancel_available: bool) -> CopyText {
    let (question, body, background_label) = match background {
        ReceiveCloseBackground::ContinueRunning => (
            QUESTION,
            "接收仍在进行。选择后台继续只关闭进度窗口，接收不受影响。",
            BACKGROUND_LABEL,
        ),
        ReceiveCloseBackground::ResumeBeforeHide => (
            QUESTION,
            "接收当前处于暂停，这是最后一个活动进度窗。选择后台继续会先恢复接收，再关闭此窗。",
            BACKGROUND_LABEL,
        ),
        ReceiveCloseBackground::KeepPaused => (
            KEEP_PAUSED_QUESTION,
            "接收当前处于暂停，仍有其它进度窗口可继续。隐藏此窗只关闭本窗口，不会自动恢复。",
            KEEP_PAUSED_LABEL,
        ),
    };
    let hint = if cancel_available {
        "取消接收后还会确认如何处理电脑上已收到的部分；手机上的源文件不会删除。"
    } else {
        "现在无法取消接收；只能先隐藏进度窗口，不会删除电脑上已收到的文件。"
    };
    CopyText {
        title: "关闭接收窗口",
        question,
        body,
        hint,
        cancel_label: CANCEL_LABEL,
        background_label,
    }
}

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
const FOCUS_KEY: &str = "cpui-receive-close-ask-focus";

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

/// 绘制关闭接收进度窗的确认框并返回本帧用户意图。默认焦点/Enter 是安全的
/// 后台选项；Tab 仅在两颗可用按钮之间移动；取消不可用时置灰不可点击。
pub(super) fn show(
    ui: &mut Ui<'_>,
    theme: &CancelTheme,
    background: ReceiveCloseBackground,
    cancel_available: bool,
) -> Option<ReceiveCloseUi> {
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
    let mut clicked: Option<ReceiveCloseUi> = None;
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
                clicked = Some(ReceiveCloseUi::CancelReceive);
            }
            if native_button(
                ui,
                text.background_label,
                BACKGROUND_WIDTH,
                focus == Focus::Background,
                true,
                theme,
            ) {
                clicked = Some(ReceiveCloseUi::ContinueInBackground);
            }
        });
    });
    let escape = ui.key_pressed(Key::Escape);
    let activate = ui.key_pressed(Key::Enter) || ui.key_pressed(Key::Space);
    if escape {
        Some(ReceiveCloseUi::ReturnToProgress)
    } else if let Some(choice) = clicked {
        Some(choice)
    } else if activate {
        Some(match focus {
            Focus::Cancel if cancel_available => ReceiveCloseUi::CancelReceive,
            _ => ReceiveCloseUi::ContinueInBackground,
        })
    } else {
        None
    }
}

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
                let color = if self.enabled {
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
        background: ReceiveCloseBackground,
        cancel_available: bool,
        open: bool,
        reports: Vec<ReceiveCloseUi>,
        submissions: Vec<ReceiveCloseUi>,
    }

    impl Harness {
        fn new(background: ReceiveCloseBackground, cancel_available: bool) -> Self {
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
                self.open = false;
            }
        }
    }

    fn setup(
        background: ReceiveCloseBackground,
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

    fn click(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut Harness,
        label: &str,
        want: Option<ReceiveCloseUi>,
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
            assert_eq!(app.reports, vec![want]);
            assert_eq!(app.submissions, vec![want]);
        } else {
            assert!(app.reports.is_empty() && app.submissions.is_empty());
        }
        ctx.frame(target, app);
        assert!(app.reports.len() <= 1);
    }

    #[test]
    fn r26_running_receive_close_asks_both_choices_with_safe_background_default() {
        let (mut ctx, mut target, mut app) = setup(ReceiveCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        let names: Vec<String> = buttons(&ctx).into_iter().map(|(n, _, _)| n).collect();
        assert_eq!(names, vec![CANCEL_LABEL, BACKGROUND_LABEL]);
        let text = labels(&ctx).join("\n");
        assert!(text.contains(QUESTION));
        assert!(text.contains("只关闭进度窗口，接收不受影响"));
        assert!(text.contains("手机上的源文件不会删除"));
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![ReceiveCloseUi::ContinueInBackground]);
        assert_eq!(app.submissions, vec![ReceiveCloseUi::ContinueInBackground]);
        assert!(!app.open);
    }

    #[test]
    fn r26_receive_escape_returns_and_background_button_click_reports_once() {
        let (mut ctx, mut target, mut app) = setup(ReceiveCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        press_key(&mut ctx, &mut target, &mut app, Key::Escape);
        assert_eq!(app.reports, vec![ReceiveCloseUi::ReturnToProgress]);
        assert!(!app.open);
        let (mut ctx, mut target, mut app) = setup(ReceiveCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        click(
            &mut ctx,
            &mut target,
            &mut app,
            BACKGROUND_LABEL,
            Some(ReceiveCloseUi::ContinueInBackground),
        );
        assert_eq!(app.reports, vec![ReceiveCloseUi::ContinueInBackground]);
    }

    #[test]
    fn r26_receive_tab_then_enter_or_click_reaches_cancel_choice() {
        let (mut ctx, mut target, mut app) = setup(ReceiveCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        press_key(&mut ctx, &mut target, &mut app, Key::Tab);
        assert!(app.reports.is_empty());
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![ReceiveCloseUi::CancelReceive]);
        let (mut ctx, mut target, mut app) = setup(ReceiveCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        click(
            &mut ctx,
            &mut target,
            &mut app,
            CANCEL_LABEL,
            Some(ReceiveCloseUi::CancelReceive),
        );
        assert_eq!(app.reports, vec![ReceiveCloseUi::CancelReceive]);
    }

    #[test]
    fn r26_receive_pressed_without_release_drag_or_right_click_never_reports() {
        let (mut ctx, mut target, mut app) = setup(ReceiveCloseBackground::ContinueRunning, true);
        ctx.frame(&mut target, &mut app);
        let cancel = button_center(&ctx, CANCEL_LABEL);
        let background = button_center(&ctx, BACKGROUND_LABEL);
        reset_input(&mut ctx);
        ctx.input.pointer = Some(cancel);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());
        ctx.input.pointer = Some(background);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());
        reset_input(&mut ctx);
        ctx.input.pointer = Some(cancel);
        ctx.input.secondary = true;
        ctx.frame(&mut target, &mut app);
        assert!(app.reports.is_empty());
        assert!(app.open);
    }

    #[test]
    fn r26_receive_paused_modes_explain_resume_last_or_keep_other_paused() {
        let (mut ctx, mut target, mut app) = setup(ReceiveCloseBackground::ResumeBeforeHide, true);
        ctx.frame(&mut target, &mut app);
        let text = labels(&ctx).join("\n");
        assert!(text.contains("这是最后一个活动进度窗"));
        assert!(text.contains("先恢复接收，再关闭此窗"));
        assert!(buttons(&ctx).iter().any(|(n, _, _)| n == BACKGROUND_LABEL));
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![ReceiveCloseUi::ContinueInBackground]);

        let (mut ctx, mut target, mut app) = setup(ReceiveCloseBackground::KeepPaused, true);
        ctx.frame(&mut target, &mut app);
        let text = labels(&ctx).join("\n");
        assert!(text.contains(KEEP_PAUSED_QUESTION));
        assert!(!text.contains(QUESTION));
        assert!(text.contains("仍有其它进度窗口可继续"));
        assert!(text.contains("不会自动恢复"));
        let names: Vec<String> = buttons(&ctx).into_iter().map(|(n, _, _)| n).collect();
        assert_eq!(names, vec![CANCEL_LABEL, KEEP_PAUSED_LABEL]);
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![ReceiveCloseUi::ContinueInBackground]);
    }

    #[test]
    fn r26_receive_unavailable_cancel_is_grey_non_activating_and_only_background() {
        let (mut ctx, mut target, mut app) = setup(ReceiveCloseBackground::ContinueRunning, false);
        ctx.frame(&mut target, &mut app);
        let text = labels(&ctx).join("\n");
        assert!(text.contains("现在无法取消接收"));
        assert!(text.contains("不会删除电脑上已收到的文件"));
        assert!(!text.contains("未获受理"));
        press_key(&mut ctx, &mut target, &mut app, Key::Tab);
        assert!(app.reports.is_empty());
        press_key(&mut ctx, &mut target, &mut app, Key::Enter);
        assert_eq!(app.reports, vec![ReceiveCloseUi::ContinueInBackground]);
        let (mut ctx, mut target, mut app) = setup(ReceiveCloseBackground::ContinueRunning, false);
        ctx.frame(&mut target, &mut app);
        click(&mut ctx, &mut target, &mut app, CANCEL_LABEL, None);
        assert!(app.open);
        press_key(&mut ctx, &mut target, &mut app, Key::Escape);
        assert_eq!(app.reports, vec![ReceiveCloseUi::ReturnToProgress]);
    }
}
