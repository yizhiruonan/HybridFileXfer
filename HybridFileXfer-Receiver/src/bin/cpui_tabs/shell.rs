//! CPUI main-window shell ported from the locked Slint snapshot (ui/app.slint
//! blob a19276c53fc0da2abbc2919beec40a72d9332f3f), limited to the shell and
//! the "接收" page.
//!
//! Scope (task-4): the tabbed header, the Receive page's status/hint cards
//! and directory editor, and the persistent bottom bar. Devices and Settings
//! are supplied by the integration closure; the former CPUI-only fourth log
//! tab has been removed, so the shell exposes exactly the three locked tabs
//! (Receive, Devices, Settings). The view never emits protocol traffic, starts
//! an engine, touches the OS/theme registry or plays with files. It only draws
//! ShellModel and reports at most one ShellAction.
//!
//! The CPUI theme and every colour are derived from the two shared tone
//! fields ShellModel.dark / ShellModel.accent; there is no OS theme lookup
//! here. accent_hover / on_accent are optional overrides for a custom system
//! accent; with only dark+accent set they derive baseline defaults
//! (#005FB8 light -> #196FBF hover; #4CC2FF dark -> #48B3EA hover).

use cpui::{Bitmap, Color, CursorIcon, Style, Theme, Ui};

use super::pilot_send_entry::SEND_FILES_LABEL;

const WINDOW_TITLE: &str = "多轨快传";

/// Slint AppWindow's page-h base: 33 tab bar + 24 body padding + 146 page
/// + 44 footer = 247px minimum window body.
const RECEIVE_PAGE_H: f32 = 146.0;
/// Rust host adds 82px to page-h while the Receive page shows pin-hint.
const PIN_HINT_GROW: f32 = 82.0;

const LIGHT_ACCENT: Color = Color::hex(0x005FB8);
const DARK_ACCENT: Color = Color::hex(0x4CC2FF);

/// Active main tab. Same numeric meaning as Slint AppWindow.tab:
/// 0 = Receive (default), 1 = Devices, 2 = Settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum MainTab {
    #[default]
    Receive,
    Devices,
    Settings,
}

impl MainTab {
    fn label(self) -> &'static str {
        match self {
            MainTab::Receive => "接收",
            MainTab::Devices => "设备",
            MainTab::Settings => "设置",
        }
    }

    /// True for tabs whose body is supplied by the host's page closure
    /// (Devices and Settings).
    fn is_external(self) -> bool {
        matches!(self, MainTab::Devices | MainTab::Settings)
    }
}

/// Slint AppWindow.status-kind: 0 idle, 1 waiting, 2 connected, 3 trouble.
/// The view only reflects this value; it never infers "connected" from
/// running, device counts or timers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum StatusKind {
    #[default]
    Idle,
    Waiting,
    Connected,
    Trouble,
}

impl StatusKind {
    /// Maps the existing host/Slint status-kind integer to the view state.
    pub(super) fn from_kind(kind: i32) -> Self {
        match kind {
            1 => StatusKind::Waiting,
            2 => StatusKind::Connected,
            3 => StatusKind::Trouble,
            _ => StatusKind::Idle,
        }
    }
}

/// Display-only state for the shell and Receive page. Field names mirror the
/// Slint AppWindow properties the host already fills; no field is persisted
/// or acted on by the view.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ShellModel {
    /// Active main tab (Slint tab).
    pub tab: MainTab,
    /// Slint running: shows the red outlined Stop button; otherwise the
    /// accent Start button. Clicking emits an intent only.
    pub running: bool,
    /// Slint status-kind (0..=3, default idle).
    pub status_kind: StatusKind,
    /// Slint status-title, e.g. 未开始接收 / 等待手机连接 / 已连接设备.
    pub status_title: String,
    /// Slint status-sub, one elided line under the title.
    pub status_sub: String,
    /// Slint message: amber validation/failure hint under the status row.
    pub message: String,
    /// Slint notice-text: green operation result under the status row.
    pub notice_text: String,
    /// Slint pin-hint: amber pinned-device mismatch warning.
    pub pin_hint: String,
    /// Slint pin-can-switch: show "改用这台" (only one ADB candidate).
    pub pin_can_switch: bool,
    /// The current host state permits an explicit local configuration clear.
    pub pin_can_clear: bool,
    /// Slint dir-text: editable receive-folder text.
    pub dir_text: String,
    /// Shared tone: Slint HfxTheme.dark (false = light tokens).
    pub dark: bool,
    /// Shared tone: effective Slint HfxTheme.accent fill colour.
    pub accent: Color,
    /// Optional exact Slint HfxTheme.accent-3 hover colour for a custom accent.
    pub accent_hover: Option<Color>,
    /// Optional exact Slint HfxTheme.on-accent text colour for a custom accent.
    pub on_accent: Option<Color>,
}

impl Default for ShellModel {
    fn default() -> Self {
        Self {
            tab: MainTab::Receive,
            running: false,
            status_kind: StatusKind::Idle,
            // Same first-frame copy as AppWindow's property defaults; this is
            // an idle display state, never an online claim.
            status_title: "未开始接收".to_owned(),
            status_sub: "点「开始接收」等待手机连接".to_owned(),
            message: String::new(),
            notice_text: String::new(),
            pin_hint: String::new(),
            pin_can_switch: false,
            pin_can_clear: false,
            dir_text: String::new(),
            dark: false,
            accent: LIGHT_ACCENT,
            accent_hover: None,
            on_accent: None,
        }
    }
}

/// One shell intent for the host to handle after the frame. Devices/Settings
/// subpage intents belong to their own models and are not returned here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ShellAction {
    /// A header tab was clicked. model.tab is already updated for the view.
    ChooseTab(MainTab),
    /// The directory LineEdit changed; carries the new in-memory text.
    SetDirectory(String),
    /// Enter confirmed the manually edited receive/resume folder text.
    CommitDirectory(String),
    Browse,
    OpenDirectory,
    /// The isolated CPUI send entry: open CPUI's own native multi-file dialog.
    /// This is only a user intent; the host owns any real send handoff and
    /// the view never stages, confirms, enqueues or claims a send.
    SendFiles,
    /// Read-only in-memory send history: explicit user intent to open/show
    /// the independent history window. Never sends, cancels or changes state.
    SendHistory,
    Pair,
    Qr,
    Start,
    Stop,
    SwitchPinned,
    ClearPinned,
}

#[derive(Clone, Copy)]
struct Palette {
    /// HfxTheme.sunken-3 / page.
    page: Color,
    /// HfxTheme.surface.
    surface: Color,
    /// HfxTheme.hover-surface.
    hover_surface: Color,
    /// HfxTheme.sunken-3 (status icon disc).
    sunken_3: Color,
    /// HfxTheme.border / border-2.
    border: Color,
    /// HfxTheme.border-strong-3.
    border_strong: Color,
    /// The built-in Fluent LineEdit/Button surface in the folder row.
    folder_control: Color,
    folder_input_border: Color,
    folder_button_border: Color,
    /// HfxTheme.text / text-dim.
    text: Color,
    text_dim: Color,
    /// HfxTheme.text-2.
    text_2: Color,
    /// HfxTheme.text-3.
    text_3: Color,
    accent: Color,
    accent_hover: Color,
    on_accent: Color,
    success: Color,
    warning: Color,
    danger: Color,
}

fn same_rgb(a: Color, b: Color) -> bool {
    const EPSILON: f32 = 0.5 / 255.0;
    (a.r - b.r).abs() < EPSILON && (a.g - b.g).abs() < EPSILON && (a.b - b.b).abs() < EPSILON
}

impl Palette {
    fn from_model(model: &ShellModel) -> Self {
        let dark = model.dark;
        let accent = model.accent;
        let accent_hover = model.accent_hover.unwrap_or_else(|| {
            let default_accent = if dark { DARK_ACCENT } else { LIGHT_ACCENT };
            if same_rgb(accent, default_accent) {
                if dark {
                    Color::hex(0x48B3EA)
                } else {
                    Color::hex(0x196FBF)
                }
            } else if dark {
                accent.mix(Color::hex(0xFFFFFF), 0.12)
            } else {
                accent.mix(Color::hex(0x000000), 0.10)
            }
        });
        // HfxTheme.on-accent: custom accents are contrast-adjusted for white
        // text; only the default dark-mode fill keeps dark text.
        let on_accent = model.on_accent.unwrap_or_else(|| {
            if dark && same_rgb(accent, DARK_ACCENT) {
                Color::hex(0x000000)
            } else {
                Color::hex(0xFFFFFF)
            }
        });
        Self {
            page: if dark {
                Color::hex(0x202020)
            } else {
                Color::hex(0xF3F3F3)
            },
            surface: if dark {
                Color::hex(0x2B2B2B)
            } else {
                Color::hex(0xFBFBFB)
            },
            hover_surface: if dark {
                Color::hex(0x2E2E2E)
            } else {
                Color::hex(0xEEEEEE)
            },
            sunken_3: if dark {
                Color::hex(0x202020)
            } else {
                Color::hex(0xF3F3F3)
            },
            border: if dark {
                Color::hex(0x262626)
            } else {
                Color::hex(0xECECEC)
            },
            border_strong: if dark {
                Color::hex(0x3A3A3A)
            } else {
                Color::hex(0xE4E4E4)
            },
            folder_control: Color::hex(if dark { 0x373737 } else { 0xFDFDFD }),
            folder_input_border: Color::hex(if dark { 0x464646 } else { 0xEDEDED }),
            folder_button_border: Color::hex(if dark { 0x494949 } else { 0xEEEEEE }),
            text: if dark {
                Color::hex(0xFFFFFF)
            } else {
                Color::hex(0x1A1A1A)
            },
            text_dim: if dark {
                Color::hex(0xFFFFFF)
            } else {
                Color::hex(0x1A1A1A)
            },
            text_2: if dark {
                Color::hex(0xCFCFCF)
            } else {
                Color::hex(0x5F5F5F)
            },
            text_3: if dark {
                Color::hex(0x9B9B9B)
            } else {
                Color::hex(0x8A8A8A)
            },
            accent,
            accent_hover,
            on_accent,
            success: if dark {
                Color::hex(0x6CCB5F)
            } else {
                Color::hex(0x0F7B0F)
            },
            warning: if dark {
                Color::hex(0xFCE100)
            } else {
                Color::hex(0x9D5D00)
            },
            danger: if dark {
                Color::hex(0xFF99A4)
            } else {
                Color::hex(0xC42B1C)
            },
        }
    }
}

/// Style inherited by CPUI's own widgets (directory LineEdit and standard
/// "浏览…"/"打开" buttons). Custom shell primitives below paint directly from
/// Palette, so they keep exact HfxTheme colours in both modes.
fn shell_theme(model: &ShellModel) -> Theme {
    let p = Palette::from_model(model);
    let mut theme = if model.dark {
        Theme::dark()
    } else {
        Theme::light()
    };
    theme.background = p.page;
    theme.foreground = p.text;
    theme.surface = p.surface;
    theme.muted = p.hover_surface;
    theme.muted_foreground = p.text_2;
    theme.border = p.border;
    theme.border_strong = p.border_strong;
    theme.accent = p.accent;
    theme.accent_hover = p.accent_hover;
    theme.accent_active = p.accent_hover;
    theme.accent_foreground = p.on_accent;
    theme.secondary = p.surface;
    theme.secondary_foreground = p.text_dim;
    theme.danger = p.danger;
    theme.danger_hover = p.danger;
    theme.danger_active = p.danger;
    theme.danger_foreground = p.on_accent;
    theme.success = p.success;
    theme.warning = p.warning;
    theme.ring = p.accent.alpha(0.35);
    theme.radius = 4.0;
    theme.radius_sm = 3.0;
    theme.radius_lg = 10.0;
    theme.font_size = 13.0;
    theme.font_size_sm = 11.0;
    theme.font_size_heading = 17.0;
    theme.control_height = 32.0;
    theme.motion = 0.1;
    theme
}

/// Keep at most one intent per frame: a press/release belongs to one control,
/// and a tab click that switches pages cannot also trigger a footer button.
fn record(slot: &mut Option<ShellAction>, next: ShellAction) {
    if slot.is_none() {
        *slot = Some(next);
    }
}

#[derive(Clone, Copy)]
enum ButtonLook {
    /// PrimaryButton: accent fill, on-accent text, accent-3 on hover.
    Primary,
    /// SecondaryButton (default/danger=false): surface fill, strong border.
    Secondary,
    /// SecondaryButton danger=true ("停止接收"): surface fill, danger border/text.
    DangerOutline,
}

/// The Slint app's own buttons are plain Rectangles (not fluent Buttons):
/// radius 4, 13px regular text, no fill change unless hovered. Repainting them
/// here keeps the real 92x32 / 108x32 / 84x26 sizes instead of CPUI's generic
/// button metrics. They are pointer actions like the Slint TouchAreas.
fn action_button(
    ui: &mut Ui<'_>,
    p: &Palette,
    label: &str,
    width: f32,
    height: f32,
    look: ButtonLook,
) -> bool {
    let (background, hover, foreground, border) = match look {
        ButtonLook::Primary => (p.accent, p.accent_hover, p.on_accent, None),
        ButtonLook::Secondary => (
            p.surface,
            p.hover_surface,
            p.text_dim,
            Some(p.border_strong),
        ),
        ButtonLook::DangerOutline => (p.surface, p.hover_surface, p.danger, Some(p.danger)),
    };
    let mut style = Style::row()
        .w(width)
        .h(height)
        .rounded(4)
        .bg(background)
        .items_center()
        .justify_center();
    if let Some(color) = border {
        style = style.border(1, color);
    }
    let (_, response) = ui
        .container(style)
        .hover(move |s| s.bg(hover))
        .children_with_response(|ui| {
            ui.text(label)
                .text_size(13.0)
                .font_normal()
                .text_color(foreground);
        });
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    response.clicked()
}

/// Slint's status/phone PNGs, colorized at 22x22 like Image.colorize.
fn status_icon(connected: bool, color: Color) -> Option<Bitmap> {
    let png: &[u8] = if connected {
        include_bytes!("../../../ui/status-check.png")
    } else {
        include_bytes!("../../../ui/status-phone.png")
    };
    let source = Bitmap::from_png(png).ok()?;
    let (width, height) = source.size();
    let rgba = source.rgba();
    let r = (color.r * 255.0 + 0.5) as u8;
    let g = (color.g * 255.0 + 0.5) as u8;
    let b = (color.b * 255.0 + 0.5) as u8;
    let mut tinted = Vec::with_capacity(rgba.len());
    for pixel in rgba.chunks_exact(4) {
        tinted.extend_from_slice(&[r, g, b, pixel[3]]);
    }
    Bitmap::from_rgba(width, height, tinted)
}

/// Slint Card: HfxTheme.surface, radius 10, 1px border, blur 8 / y-offset 2
/// shadow #10182810.
fn card_style(p: &Palette) -> Style {
    Style::column()
        .w_fill()
        .bg(p.surface)
        .rounded(10)
        .border(1, p.border)
        .shadow(8, 2, Color::hex(0x101828).alpha(16.0 / 255.0))
}

/// One of the three TabItems. Active = accent semibold label + a single
/// 28x2 radius-1 accent underline centred at x=30, y=28; inactive = text-2.
/// Hover only paints HfxTheme.hover-surface (radius 6, 100ms in Slint; CPUI's
/// theme motion is 0.1s). The label is the accessible name.
fn tab_item(ui: &mut Ui<'_>, p: &Palette, label: &str, active: bool) -> bool {
    let hover = p.hover_surface;
    let style = Style::row()
        .w(88)
        .h(32)
        .rounded(6)
        .bg(p.page.alpha(0.0))
        .items_center()
        .justify_center();
    let (_, response) = ui
        .container(style)
        .hover(move |s| s.bg(hover))
        .children_with_response(|ui| {
            if active {
                ui.text(label)
                    .text_size(13.0)
                    .line_height(18.0)
                    .font_semibold()
                    .text_color(p.accent);
                // The one sliding underline from AppWindow: tab.x + (88-28)/2,
                // tab.y + tab.height - 4. The tab is 32 high, so it sits at 28.
                ui.container(
                    Style::row()
                        .absolute()
                        .left(30)
                        .top(28)
                        .w(28)
                        .h(2)
                        .rounded(1)
                        .bg(p.accent),
                )
                .children(|_| {});
            } else {
                ui.text(label)
                    .text_size(13.0)
                    .line_height(18.0)
                    .font_normal()
                    .text_color(p.text_2);
            }
        });
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    response.clicked()
}

/// Tab bar: 32px row with 8px side padding and 2px gap, then its 1px bottom
/// divider. Clicking updates the local tab display state immediately so
/// the just-selected page renders this frame; ChooseTab informs the host.
fn render_tabs(
    ui: &mut Ui<'_>,
    model: &mut ShellModel,
    p: &Palette,
    action: &mut Option<ShellAction>,
) {
    ui.container(Style::column().w_fill().h(33).bg(p.page))
        .children(|ui| {
            ui.container(
                Style::row()
                    .w_fill()
                    .h(32)
                    .pl(8)
                    .pr(8)
                    .gap(2)
                    .items_center(),
            )
            .children(|ui| {
                for tab in [MainTab::Receive, MainTab::Devices, MainTab::Settings] {
                    let active = model.tab == tab;
                    if tab_item(ui, p, tab.label(), active) {
                        model.tab = tab;
                        record(action, ShellAction::ChooseTab(tab));
                    }
                }
            });
            ui.container(Style::row().w_fill().h(1).bg(p.border))
                .children(|_| {});
        });
}

/// Status card: 40px icon disc + title(17 semibold)/sub(11, elided), then
/// optional pin hint (amber warning, 12px + optional 84x26 buttons), then
/// optional amber message and green notice. Nothing here synthesizes data.
fn render_status_card(
    ui: &mut Ui<'_>,
    model: &mut ShellModel,
    p: &Palette,
    action: &mut Option<ShellAction>,
) {
    let status_color = match model.status_kind {
        StatusKind::Connected => p.success,
        StatusKind::Trouble => p.warning,
        StatusKind::Waiting | StatusKind::Idle => p.text_3,
    };
    let connected = model.status_kind == StatusKind::Connected;
    ui.container(card_style(p)).children(|ui| {
        ui.container(
            Style::row()
                .w_fill()
                .gap(12)
                .items_center()
                .pl(14)
                .pr(14)
                .pt(12)
                .pb(12),
        )
        .children(|ui| {
            ui.container(Style::row().w(40).h(40).rounded(20).bg(p.sunken_3).center())
                .children(|ui| {
                    if let Some(bitmap) = status_icon(connected, status_color) {
                        ui.image(&bitmap).size(22, 22);
                    }
                });
            ui.container(Style::column().w_fill().gap(2))
                .children(|ui| {
                    ui.text(model.status_title.as_str())
                        .text_size(17.0)
                        .line_height(22.0)
                        .font_semibold()
                        .text_color(p.text_dim);
                    if !model.status_sub.is_empty() {
                        ui.text(model.status_sub.as_str())
                            .text_size(11.0)
                            .line_height(15.0)
                            .text_color(p.text_2)
                            .truncate()
                            .w_fill();
                    }
                });
            // CPUI-only history entry: a local read-only history view, kept
            // in the status card so footer geometry stays untouched at every width.
            // User feedback (2026-12-26): make this button white/neutral like the
            // other secondary controls instead of the accent-blue primary fill.
            if action_button(ui, p, "发送记录", 84.0, 26.0, ButtonLook::Secondary) {
                record(action, ShellAction::SendHistory);
            }
        });

        if !model.pin_hint.is_empty() {
            ui.container(Style::column().w_fill().pl(14).pr(14).pb(10).gap(6))
                .children(|ui| {
                    ui.text(model.pin_hint.as_str())
                        .text_size(12.0)
                        .line_height(16.0)
                        .text_color(p.warning)
                        .w_fill();
                    ui.container(Style::row().w_fill().gap(6).items_center())
                        .children(|ui| {
                            if model.pin_can_switch
                                && action_button(
                                    ui,
                                    p,
                                    "改用这台",
                                    84.0,
                                    26.0,
                                    ButtonLook::Secondary,
                                )
                            {
                                record(action, ShellAction::SwitchPinned);
                            }
                            if model.pin_can_clear
                                && action_button(
                                    ui,
                                    p,
                                    "清除指定",
                                    84.0,
                                    26.0,
                                    ButtonLook::Secondary,
                                )
                            {
                                record(action, ShellAction::ClearPinned);
                            }
                        });
                });
        }

        if !model.message.is_empty() {
            ui.container(Style::column().w_fill().pl(14).pr(14).pb(10))
                .children(|ui| {
                    ui.text(model.message.as_str())
                        .text_size(12.0)
                        .line_height(16.0)
                        .text_color(p.warning)
                        .w_fill();
                });
        }

        if !model.notice_text.is_empty() {
            ui.container(Style::column().w_fill().pl(14).pr(14).pb(10))
                .children(|ui| {
                    ui.text(model.notice_text.as_str())
                        .text_size(12.0)
                        .line_height(16.0)
                        .text_color(p.success)
                        .w_fill();
                });
        }
    });
}

/// "接收/续传文件夹" card: 11px tertiary label above a 32px row with the editable
/// directory (fluent-style CPUI text input, placeholder D:\接收文件夹) and
/// standard "浏览…"/"打开" buttons. Typing edits only model.dir_text and emits
/// SetDirectory; Browse/OpenDirectory are intents — no file system access.
fn render_folder_card(
    ui: &mut Ui<'_>,
    model: &mut ShellModel,
    p: &Palette,
    action: &mut Option<ShellAction>,
) {
    ui.container(card_style(p)).children(|ui| {
        ui.container(Style::column().w_fill().pl(14).pr(14).pt(10).pb(10).gap(6))
            .children(|ui| {
                ui.text("接收/续传文件夹")
                    .text_size(11.0)
                    .line_height(13.0)
                    .text_color(p.text_3);
                ui.container(Style::row().w_fill().h(32).gap(6).items_center())
                    .children(|ui| {
                        let mut folder = ui.theme();
                        folder.surface = p.folder_control;
                        folder.border = p.folder_input_border;
                        folder.border_strong = p.folder_button_border;
                        let response = ui.with_theme(folder, |ui| {
                            ui.text_input(&mut model.dir_text)
                                .placeholder("D:\\接收文件夹")
                                .w_fill()
                                .response()
                        });
                        if response.submitted() {
                            // Enter confirms the manually typed directory for the
                            // next receive/resume session and persisted config.
                            ui.clear_focus();
                            record(action, ShellAction::CommitDirectory(model.dir_text.clone()));
                        } else if response.changed() {
                            record(action, ShellAction::SetDirectory(model.dir_text.clone()));
                        }
                        // Keep automatic text sizing; only trim horizontal padding.
                        folder.spacing *= 0.875;
                        ui.with_theme(folder, |ui| {
                            if ui.button("浏览…").outline().clicked() {
                                record(action, ShellAction::Browse);
                            }
                            if ui.button("打开").outline().clicked() {
                                record(action, ShellAction::OpenDirectory);
                            }
                        });
                    });
            });
    });
}

/// The Receive page body: ScrollView -> 12px padding -> vertical page with 9px
/// gap. Its minimum height follows the Slint page-h for this tab (146,
/// plus 82 while the pinned-device hint is present); content can grow
/// naturally for the hint/message/notice. The background remains the window
/// page colour so extra height never becomes a fake card.
fn render_receive(
    ui: &mut Ui<'_>,
    model: &mut ShellModel,
    p: &Palette,
    action: &mut Option<ShellAction>,
) {
    let page_min_h = RECEIVE_PAGE_H
        + if model.pin_hint.is_empty() {
            0.0
        } else {
            PIN_HINT_GROW
        };
    ui.scroll().w_fill().h_fill().children(|ui| {
        ui.container(Style::column().w_fill().p(12)).children(|ui| {
            ui.container(Style::column().w_fill().gap(9).min_h(page_min_h))
                .children(|ui| {
                    render_status_card(ui, model, p, action);
                    render_folder_card(ui, model, p, action);
                });
        });
    });
}

/// Host feedback for the Devices and Settings pages. The persistent footer
/// (including "配对手机"/"扫码连接"/"开始接收") is drawn on every tab, but the
/// Receive page's status card is not. Without this strip a refusal written to
/// `ShellModel::message` on another tab only enlarged the window and stayed
/// invisible until the user happened to return to Receive. This is the same
/// read-only presentation of the same real host fields as render_status_card:
/// amber message, green notice, 12px/16px lines. It emits no action and never
/// writes the model. One line costs 26px, matching the height term the host
/// already reserves for each non-empty field.
fn render_external_feedback(ui: &mut Ui<'_>, model: &ShellModel, p: &Palette) {
    if model.message.is_empty() && model.notice_text.is_empty() {
        return;
    }
    ui.container(
        Style::column()
            .w_fill()
            .bg(p.surface)
            .pl(14)
            .pr(14)
            .pt(5)
            .pb(5),
    )
    .children(|ui| {
        if !model.message.is_empty() {
            ui.text(model.message.as_str())
                .text_size(12.0)
                .line_height(16.0)
                .text_color(p.warning)
                .w_fill();
        }
        if !model.notice_text.is_empty() {
            ui.text(model.notice_text.as_str())
                .text_size(12.0)
                .line_height(16.0)
                .text_color(p.success)
                .w_fill();
        }
    });
}

/// Persistent footer outside the body scroller: 44 high with 12px bottom
/// padding, 12px side padding, 8px gap. Left: "配对手机"(92x32 secondary) and
/// "扫码连接"(92x32 secondary); right: "开始接收"(108x32 accent primary) when
/// idle or "停止接收"(92x32 red outline) while running, never both.
fn render_footer(
    ui: &mut Ui<'_>,
    model: &ShellModel,
    p: &Palette,
    action: &mut Option<ShellAction>,
) {
    ui.container(
        Style::row()
            .w_fill()
            .h(44)
            .pl(12)
            .pr(12)
            .pb(12)
            .gap(8)
            .items_center(),
    )
    .children(|ui| {
        if action_button(ui, p, "配对手机", 92.0, 32.0, ButtonLook::Secondary) {
            record(action, ShellAction::Pair);
        }
        if action_button(ui, p, "扫码连接", 92.0, 32.0, ButtonLook::Secondary) {
            record(action, ShellAction::Qr);
        }
        // CPUI-only private send entry (task-25): opens the host's own file
        // dialog. It is not the Slint/CLI send path and touches no OS
        // registration, SendTo shortcut or official tray.
        if action_button(ui, p, SEND_FILES_LABEL, 108.0, 32.0, ButtonLook::Secondary) {
            record(action, ShellAction::SendFiles);
        }
        ui.spacer();
        if model.running {
            if action_button(ui, p, "停止接收", 92.0, 32.0, ButtonLook::DangerOutline) {
                record(action, ShellAction::Stop);
            }
        } else if action_button(ui, p, "开始接收", 108.0, 32.0, ButtonLook::Primary) {
            record(action, ShellAction::Start);
        }
    });
}

/// Draws the CPUI shell into the current window and returns at most one
/// intent. The external page closure is invoked exactly once on a frame
/// only while Devices or Settings is the active tab, after the shared tone
/// theme has been installed; it is never called on Receive. The slot handed
/// to it is the remaining full-width/full-height body column (no extra scroll
/// or padding), so the subpage brings its own page padding/content. When a
/// tab click switches from Receive, the local tab state changes before the
/// body is drawn and the external page is used for that new active tab.
pub(super) fn show(
    ui: &mut Ui<'_>,
    model: &mut ShellModel,
    page: impl FnOnce(&mut cpui::Ui<'_>, MainTab),
) -> Option<ShellAction> {
    ui.set_title(WINDOW_TITLE);
    ui.set_theme(shell_theme(model));
    let palette = Palette::from_model(model);
    let mut action: Option<ShellAction> = None;

    ui.container(Style::column().w_fill().h_fill().bg(palette.page))
        .children(|ui| {
            render_tabs(ui, model, &palette, &mut action);

            if model.tab.is_external() {
                let active = model.tab;
                // Only the active host-page callback is used; Receive draws
                // its own page below and never consumes the closure.
                ui.container(Style::column().w_fill().h_fill().bg(palette.page))
                    .children(move |ui| {
                        page(ui, active);
                    });
                // Footer actions are available here too, so any refusal or
                // result the host writes to the shared feedback fields must
                // be visible on this page as well (not only on Receive).
                render_external_feedback(ui, model, &palette);
            } else {
                render_receive(ui, model, &palette, &mut action);
            }

            render_footer(ui, model, &palette, &mut action);
        });

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::accesskit::Role;
    use cpui::{App, Context, Offscreen};

    struct Harness {
        model: ShellModel,
        action: Option<ShellAction>,
        actions_emitted: usize,
        /// Number of times the external-page closure ran during the last frame.
        page_calls: usize,
        /// Total calls over all frames (proves it only runs on active externals).
        total_page_calls: usize,
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let mut calls = 0usize;
            let action = show(ui, &mut self.model, |ui, tab| {
                calls += 1;
                // Marker text makes the external-page insertion observable
                // without inventing any real device/setting data.
                match tab {
                    MainTab::Devices => {
                        ui.text("外部设备页");
                    }
                    MainTab::Settings => {
                        ui.text("外部设置页");
                    }
                    MainTab::Receive => {
                        ui.text("外部回调不应在接收页调用");
                    }
                }
            });
            assert_eq!(calls, usize::from(self.model.tab.is_external()));
            self.page_calls = calls;
            self.total_page_calls += calls;
            if let Some(action) = action {
                self.actions_emitted += 1;
                self.action = Some(action);
            }
        }
    }

    fn setup(model: ShellModel, width: f32, height: f32) -> (Context, Offscreen, Harness) {
        let target = Offscreen::new(width, height, 1.0).expect("offscreen CPUI needs a font");
        let ctx = Context::new(Theme::light());
        let app = Harness {
            model,
            action: None,
            actions_emitted: 0,
            page_calls: 0,
            total_page_calls: 0,
        };
        (ctx, target, app)
    }

    fn all_text(ctx: &Context) -> Vec<String> {
        ctx.accessibility()
            .nodes
            .iter()
            .flat_map(|(_, node)| [node.label(), node.value()])
            .flatten()
            .map(str::to_owned)
            .collect()
    }

    fn text_of(ctx: &Context) -> String {
        all_text(ctx).join(" | ")
    }

    fn has_exact(ctx: &Context, label: &str) -> bool {
        ctx.accessibility()
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some(label) || node.value() == Some(label))
    }

    fn bounds_of(ctx: &Context, label: &str) -> (f64, f64, f64, f64) {
        let (_, node) = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, node)| node.label() == Some(label) || node.value() == Some(label))
            .unwrap_or_else(|| panic!("no accessible node labelled {label}"));
        let b = node.bounds().expect("accessible bounds");
        (b.x0, b.y0, b.x1, b.y1)
    }

    fn centre_of(ctx: &Context, label: &str) -> (f32, f32) {
        let (x0, y0, x1, y1) = bounds_of(ctx, label);
        (((x0 + x1) / 2.0) as f32, ((y0 + y1) / 2.0) as f32)
    }

    fn centre_of_role(ctx: &Context, role: Role) -> (f32, f32) {
        let (_, node) = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, node)| node.role() == role)
            .unwrap_or_else(|| panic!("no accessible node with role {role:?}"));
        let b = node.bounds().expect("accessible bounds");
        (((b.x0 + b.x1) / 2.0) as f32, ((b.y0 + b.y1) / 2.0) as f32)
    }

    fn click_at(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, at: (f32, f32)) {
        app.action = None;
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(target, app);
        assert_eq!(app.action, None, "a press alone must not act");
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(target, app);
        ctx.input.pointer = None;
        ctx.input.released = false;
        ctx.frame(target, app);
    }

    fn click(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, label: &str) {
        let at = centre_of(ctx, label);
        click_at(ctx, target, app, at);
    }

    fn render(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness) {
        app.action = None;
        ctx.frame(target, app);
    }

    #[test]
    fn idle_receive_shell_uses_baseline_copy_sizes_and_footer_placement() {
        for (w, h) in [(560.0_f32, 247.0_f32), (520.0_f32, 247.0_f32)] {
            let (mut ctx, mut target, mut app) = setup(ShellModel::default(), w, h);
            render(&mut ctx, &mut target, &mut app);
            assert_eq!(app.action, None, "rendering must not emit an intent");
            assert_eq!(
                app.page_calls, 0,
                "Receive must not use the external page callback"
            );
            assert_eq!(app.model.tab, MainTab::Receive);
            assert!(!app.model.running);
            assert_eq!(app.model.status_kind, StatusKind::Idle);

            let text = text_of(&ctx);
            for label in [
                "接收",
                "设备",
                "设置",
                "未开始接收",
                "点「开始接收」等待手机连接",
                "接收/续传文件夹",
                "配对手机",
                "扫码连接",
                "开始接收",
            ] {
                assert!(
                    text.contains(label),
                    "at {w}x{h} missing UI copy {label}: {text}"
                );
            }
            assert!(
                !has_exact(&ctx, "停止接收"),
                "idle shell must not show Stop"
            );
            assert!(
                !has_exact(&ctx, "改用这台"),
                "no pinned-device hint by default"
            );
            assert!(
                !has_exact(&ctx, "清除指定"),
                "no pinned-device controls by default"
            );
            assert!(!text.contains("外部设备页") && !text.contains("外部设置页"));
            assert!(
                !has_exact(&ctx, "日志"),
                "the removed log tab must not render: {text}"
            );
            assert!(!text.contains("宿主日志页"));
            assert!(!text.contains("清空"));

            // Footer sits below the 33px tab bar + flexible body: its top is at
            // height-44 = 203 at 247px. Labels must be inside the window and not
            // clipped into the page region.
            for label in ["配对手机", "扫码连接", "开始接收"] {
                let (x0, y0, x1, y1) = bounds_of(&ctx, label);
                assert!(
                    x0 >= 0.0 && x1 <= w as f64 + 0.5,
                    "{label} outside width at {w}x{h}"
                );
                assert!(
                    y0 >= 203.0 - 0.5,
                    "{label} should sit in the footer: y0={y0} at {w}x{h}"
                );
                assert!(
                    y1 <= h as f64 + 0.5,
                    "{label} clipped at bottom at {w}x{h}: y1={y1}"
                );
            }
            // The fluent input and standard buttons are CPUI's own widgets.
            let (ix0, iy0, ix1, iy1) = {
                let (_, node) = ctx
                    .accessibility()
                    .nodes
                    .into_iter()
                    .find(|(_, n)| n.role() == Role::TextInput)
                    .expect("directory LineEdit is an accessible input");
                let b = node.bounds().expect("input bounds");
                (b.x0, b.y0, b.x1, b.y1)
            };
            assert!(ix0 >= 0.0 && ix1 <= w as f64 + 0.5, "input outside width");
            assert!(
                iy0 >= 0.0 && iy1 <= 203.0,
                "input must remain in the page above the footer"
            );
            assert!(has_exact(&ctx, "浏览…") && has_exact(&ctx, "打开"));
        }
    }

    #[test]
    fn shared_tone_dark_accent_drives_palette_without_any_os_lookup() {
        let light = Palette::from_model(&ShellModel::default());
        assert_eq!(light.page, Color::hex(0xF3F3F3));
        assert_eq!(light.surface, Color::hex(0xFBFBFB));
        assert_eq!(light.accent, Color::hex(0x005FB8));
        assert_eq!(light.accent_hover, Color::hex(0x196FBF));
        assert_eq!(light.on_accent, Color::hex(0xFFFFFF));
        assert_eq!(light.text, Color::hex(0x1A1A1A));
        assert_eq!(light.text_3, Color::hex(0x8A8A8A));
        assert_eq!(light.success, Color::hex(0x0F7B0F));
        assert_eq!(light.warning, Color::hex(0x9D5D00));
        assert_eq!(light.danger, Color::hex(0xC42B1C));

        let dark_model = ShellModel {
            dark: true,
            accent: Color::hex(0x4CC2FF),
            ..ShellModel::default()
        };
        let dark = Palette::from_model(&dark_model);
        assert_eq!(dark.page, Color::hex(0x202020));
        assert_eq!(dark.surface, Color::hex(0x2B2B2B));
        assert_eq!(dark.hover_surface, Color::hex(0x2E2E2E));
        assert_eq!(dark.border, Color::hex(0x262626));
        assert_eq!(dark.border_strong, Color::hex(0x3A3A3A));
        assert_eq!(dark.text, Color::hex(0xFFFFFF));
        assert_eq!(dark.text_2, Color::hex(0xCFCFCF));
        assert_eq!(dark.accent_hover, Color::hex(0x48B3EA));
        assert_eq!(dark.on_accent, Color::hex(0x000000));
        assert_eq!(dark.success, Color::hex(0x6CCB5F));
        assert_eq!(dark.warning, Color::hex(0xFCE100));
        assert_eq!(dark.danger, Color::hex(0xFF99A4));

        let custom_model = ShellModel {
            accent: Color::hex(0x123456),
            accent_hover: Some(Color::hex(0x234567)),
            on_accent: Some(Color::hex(0xFFFFFF)),
            ..ShellModel::default()
        };
        let custom = Palette::from_model(&custom_model);
        assert_eq!(custom.accent, Color::hex(0x123456));
        assert_eq!(custom.accent_hover, Color::hex(0x234567));
        assert_eq!(custom.on_accent, Color::hex(0xFFFFFF));
    }

    #[test]
    fn tabs_emit_choose_tab_once_and_call_external_page_only_when_active() {
        let (mut ctx, mut target, mut app) = setup(ShellModel::default(), 560.0, 247.0);
        render(&mut ctx, &mut target, &mut app);
        assert_eq!(app.page_calls, 0);
        assert_eq!(app.total_page_calls, 0);
        assert_eq!(app.action, None);

        click(&mut ctx, &mut target, &mut app, "设备");
        assert_eq!(app.action, Some(ShellAction::ChooseTab(MainTab::Devices)));
        assert_eq!(app.model.tab, MainTab::Devices);
        assert_eq!(
            app.page_calls, 1,
            "external Devices callback runs once on the active frame"
        );
        assert!(app.total_page_calls > 0);
        assert_eq!(app.actions_emitted, 1);
        let text = text_of(&ctx);
        assert!(
            text.contains("外部设备页"),
            "external page must be inserted: {text}"
        );
        assert!(
            !text.contains("未开始接收"),
            "Receive card must not render under Devices"
        );
        assert!(
            has_exact(&ctx, "配对手机")
                && has_exact(&ctx, "扫码连接")
                && has_exact(&ctx, "开始接收")
        );

        // A stable follow-up frame does not re-emit the tab intent and still
        // invokes the external page exactly once (never duplicated).
        render(&mut ctx, &mut target, &mut app);
        assert_eq!(app.action, None);
        assert_eq!(app.model.tab, MainTab::Devices);
        assert_eq!(app.page_calls, 1);
        assert_eq!(app.actions_emitted, 1);

        click(&mut ctx, &mut target, &mut app, "设置");
        assert_eq!(app.action, Some(ShellAction::ChooseTab(MainTab::Settings)));
        assert_eq!(app.model.tab, MainTab::Settings);
        assert_eq!(app.page_calls, 1);
        assert_eq!(app.actions_emitted, 2);
        assert!(
            text_of(&ctx).contains("外部设置页"),
            "Settings page inserted"
        );
        assert!(
            !text_of(&ctx).contains("外部设备页"),
            "only the active external page runs"
        );

        click(&mut ctx, &mut target, &mut app, "接收");
        assert_eq!(app.action, Some(ShellAction::ChooseTab(MainTab::Receive)));
        assert_eq!(app.model.tab, MainTab::Receive);
        assert_eq!(app.actions_emitted, 3);
        assert_eq!(
            app.page_calls, 0,
            "Receive must not invoke the external callback"
        );
        let back = text_of(&ctx);
        assert!(back.contains("未开始接收"));
        assert!(!back.contains("外部设置页") && !back.contains("外部设备页"));
        let total_before = app.total_page_calls;
        render(&mut ctx, &mut target, &mut app);
        assert_eq!(
            app.total_page_calls, total_before,
            "no external calls while Receive is active"
        );
    }

    #[test]
    fn footer_buttons_emit_intents_without_changing_host_owned_state() {
        let (mut ctx, mut target, mut app) = setup(ShellModel::default(), 560.0, 247.0);
        render(&mut ctx, &mut target, &mut app);

        click(&mut ctx, &mut target, &mut app, "配对手机");
        assert_eq!(app.action, Some(ShellAction::Pair));
        assert!(!app.model.running);
        assert_eq!(app.model.tab, MainTab::Receive);
        assert_eq!(app.model.status_kind, StatusKind::Idle);

        click(&mut ctx, &mut target, &mut app, "扫码连接");
        assert_eq!(app.action, Some(ShellAction::Qr));
        assert!(!app.model.running);
        assert_eq!(app.model.status_kind, StatusKind::Idle);

        click(&mut ctx, &mut target, &mut app, "开始接收");
        assert_eq!(app.action, Some(ShellAction::Start));
        assert!(
            !app.model.running,
            "the view must not claim Start succeeded"
        );
        assert!(has_exact(&ctx, "开始接收"));

        // Only the host flips running/status. The view then reveals Stop in
        // the same right-hand slot and removes Start.
        app.model.running = true;
        app.model.status_kind = StatusKind::Waiting;
        app.model.status_title = "正在找手机…".into();
        app.model.status_sub = "等待手机连接".into();
        render(&mut ctx, &mut target, &mut app);
        assert_eq!(app.action, None);
        assert!(has_exact(&ctx, "停止接收"));
        assert!(
            !has_exact(&ctx, "开始接收"),
            "Start is replaced by Stop while running"
        );
        let text = text_of(&ctx);
        assert!(text.contains("正在找手机…"));
        assert!(
            has_exact(&ctx, "配对手机") && has_exact(&ctx, "扫码连接"),
            "pair/QR stay visible"
        );

        click(&mut ctx, &mut target, &mut app, "停止接收");
        assert_eq!(app.action, Some(ShellAction::Stop));
        assert!(
            app.model.running,
            "the view only reports Stop; host owns running"
        );
    }

    #[test]
    fn directory_edit_is_in_memory_and_browse_open_emit_intents_only() {
        let (mut ctx, mut target, mut app) = setup(ShellModel::default(), 560.0, 247.0);
        render(&mut ctx, &mut target, &mut app);

        click(&mut ctx, &mut target, &mut app, "浏览…");
        assert_eq!(app.action, Some(ShellAction::Browse));
        assert_eq!(
            app.model.dir_text, "",
            "Browse must not fabricate a chosen path"
        );

        click(&mut ctx, &mut target, &mut app, "打开");
        assert_eq!(app.action, Some(ShellAction::OpenDirectory));
        assert_eq!(app.model.dir_text, "");

        // Focus CPUI's own directory input and type one character. The input
        // updates the in-memory model and the view reports SetDirectory.
        let at = centre_of_role(&ctx, Role::TextInput);
        click_at(&mut ctx, &mut target, &mut app, at);
        assert_eq!(
            app.action, None,
            "focusing the directory box is not an action"
        );
        app.action = None;
        ctx.input.text.push('X');
        ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.model.dir_text, "X",
            "typed text lives in the display model only"
        );
        assert_eq!(app.action, Some(ShellAction::SetDirectory("X".to_owned())));

        // A later frame with no new edit is quiet again.
        render(&mut ctx, &mut target, &mut app);
        assert_eq!(app.action, None);
        assert_eq!(app.model.dir_text, "X");

        // Enter confirms the manually typed folder as a separate intent;
        // the view itself still performs no I/O or persistence.
        app.action = None;
        ctx.input.keys.push(cpui::Key::Enter);
        ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.action,
            Some(ShellAction::CommitDirectory("X".to_owned()))
        );
        render(&mut ctx, &mut target, &mut app);
        assert_eq!(app.action, None);
    }

    #[test]
    fn pinned_hint_buttons_and_status_hints_render_real_states_only() {
        let mut model = ShellModel {
            pin_hint: "配置里指定的设备不在当前连接里".into(),
            pin_can_switch: true,
            pin_can_clear: true,
            message: "端口号不正确".into(),
            notice_text: "已保留进度".into(),
            ..ShellModel::default()
        };
        // pin-hint alone grows page-h to 228 -> window 329 at baseline chrome.
        let (mut ctx, mut target, mut app) = setup(model.clone(), 560.0, 329.0);
        render(&mut ctx, &mut target, &mut app);
        let text = text_of(&ctx);
        assert!(text.contains("配置里指定的设备不在当前连接里"));
        assert!(text.contains("端口号不正确"));
        assert!(text.contains("已保留进度"));
        assert_eq!(
            app.model.status_kind,
            StatusKind::Idle,
            "warnings do not invent a connection"
        );
        assert_eq!(app.action, None);

        for label in ["改用这台", "清除指定"] {
            let (x0, y0, x1, y1) = bounds_of(&ctx, label);
            assert!(
                x0 >= 0.0 && x1 <= 560.5 && y0 >= 0.0 && y1 <= 329.5,
                "{label} clipped"
            );
        }
        click(&mut ctx, &mut target, &mut app, "改用这台");
        assert_eq!(app.action, Some(ShellAction::SwitchPinned));
        assert_eq!(
            app.model.pin_hint, "配置里指定的设备不在当前连接里",
            "host decides when to clear it"
        );

        click(&mut ctx, &mut target, &mut app, "清除指定");
        assert_eq!(app.action, Some(ShellAction::ClearPinned));
        assert!(
            !app.model.pin_hint.is_empty(),
            "view never clears the notice itself"
        );

        // With more than one ADB candidate the host hides "改用这台"; only
        // "清除指定" remains. Message/notice can be independently blank.
        model.pin_can_switch = false;
        model.message.clear();
        app.model = model;
        render(&mut ctx, &mut target, &mut app);
        let text = text_of(&ctx);
        assert!(!has_exact(&ctx, "改用这台"));
        assert!(has_exact(&ctx, "清除指定"));
        assert!(!text.contains("端口号不正确"));
        assert!(text.contains("已保留进度"));
        app.model.pin_can_clear = false;
        render(&mut ctx, &mut target, &mut app);
        assert!(!has_exact(&ctx, "清除指定"));
        assert!(!has_exact(&ctx, "改用这台"));
        assert!(text_of(&ctx).contains("配置里指定的设备不在当前连接里"));
    }

    #[test]
    fn footer_actions_on_devices_and_settings_keep_host_feedback_visible() {
        // A blocked footer action on these pages used to write shell.message
        // while only the Receive status card drew it. Both pages must show the
        // same host fields, inside the real window above the persistent footer.
        let message = "这个样品未开启隔离配对，请使用新的配对试用样品";
        let notice = "已保留进度";
        for (tab, page_copy) in [
            (MainTab::Devices, "外部设备页"),
            (MainTab::Settings, "外部设置页"),
        ] {
            let model = ShellModel {
                tab,
                message: message.to_owned(),
                notice_text: notice.to_owned(),
                ..ShellModel::default()
            };
            // 247 base + 26 status_message + 26 operation_notice, exactly the
            // height the host requests through layout::heights for this state.
            let (mut ctx, mut target, mut app) = setup(model, 560.0, 299.0);
            render(&mut ctx, &mut target, &mut app);
            let text = text_of(&ctx);
            assert!(
                text.contains(page_copy),
                "{tab:?} must still draw its real page: {text}"
            );
            assert!(
                !text.contains("未开始接收"),
                "{tab:?} must not draw the Receive status card"
            );
            for line in [message, notice] {
                assert!(
                    text.contains(line),
                    "{tab:?} hid host feedback {line}: {text}"
                );
                let (x0, y0, x1, y1) = bounds_of(&ctx, line);
                assert!(
                    x0 >= -0.5 && x1 <= 560.5 && y0 >= -0.5 && y1 <= 299.5,
                    "{tab:?} feedback {line} lies outside the window: {x0},{y0},{x1},{y1}"
                );
                assert!(
                    y1 <= 299.0 - 44.0 + 0.5,
                    "{tab:?} feedback {line} must stay above the footer: y1={y1}"
                );
            }
            assert_eq!(app.action, None, "feedback alone emits no action");
            // The footer is live on the same frame; its intent still comes
            // from the view, and the host-owned feedback stays readable after.
            click(&mut ctx, &mut target, &mut app, "配对手机");
            assert_eq!(app.action, Some(ShellAction::Pair));
            assert!(
                text_of(&ctx).contains(message),
                "refusal must remain readable after a footer click on {tab:?}"
            );
            click(&mut ctx, &mut target, &mut app, "扫码连接");
            assert_eq!(app.action, Some(ShellAction::Qr));
            assert!(text_of(&ctx).contains(message));
            assert_eq!(
                app.model.tab, tab,
                "the view must not switch tabs by itself"
            );
            assert_eq!(app.page_calls, 1, "exactly one external page per frame");
        }
    }

    #[test]
    fn footer_send_files_entry_is_visible_and_emits_only_an_explicit_intent() {
        // task-25: the CPUI trial gets its own visible send entry in the
        // persistent footer. It must fit at the minimum width, remain
        // visible on idle/running frames, and only report the user's click.
        for (w, h) in [(560.0_f32, 247.0_f32), (520.0_f32, 247.0_f32)] {
            let (mut ctx, mut target, mut app) = setup(ShellModel::default(), w, h);
            render(&mut ctx, &mut target, &mut app);
            assert_eq!(app.action, None, "drawing the new entry emits nothing");
            assert!(has_exact(&ctx, SEND_FILES_LABEL));
            let (x0, y0, x1, y1) = bounds_of(&ctx, SEND_FILES_LABEL);
            assert!(
                x0 >= 0.0 && x1 <= w as f64 + 0.5,
                "send entry outside {w}px width: {x0}..{x1}"
            );
            assert!(
                y0 >= 203.0 - 0.5 && y1 <= h as f64 + 0.5,
                "send entry should sit in the footer at {w}x{h}: {y0}..{y1}"
            );
            assert!(!has_exact(&ctx, "停止接收"));
            click(&mut ctx, &mut target, &mut app, SEND_FILES_LABEL);
            assert_eq!(app.action, Some(ShellAction::SendFiles));
            assert!(!app.model.running, "view never starts receiving or sending");
            assert_eq!(app.model.tab, MainTab::Receive);
            assert_eq!(app.model.status_kind, StatusKind::Idle);
            assert!(app.model.message.is_empty() && app.model.notice_text.is_empty());
            assert!(!text_of(&ctx).contains("已发送"));
        }

        // Running state keeps the same clear entry; Stop stays in its own
        // right-hand slot.
        let mut running = ShellModel::default();
        running.running = true;
        let (mut ctx, mut target, mut app) = setup(running, 520.0, 247.0);
        render(&mut ctx, &mut target, &mut app);
        assert!(has_exact(&ctx, SEND_FILES_LABEL));
        assert!(has_exact(&ctx, "停止接收"));
        click(&mut ctx, &mut target, &mut app, SEND_FILES_LABEL);
        assert_eq!(app.action, Some(ShellAction::SendFiles));
        assert!(
            app.model.running,
            "host remains sole owner of running state"
        );
    }

    #[test]
    fn receive_status_history_entry_is_visible_at_minimum_width_and_emits_only_typed_intent() {
        let (mut ctx, mut target, mut app) = setup(ShellModel::default(), 520.0, 247.0);
        render(&mut ctx, &mut target, &mut app);
        assert_eq!(app.action, None, "drawing the history entry emits nothing");
        assert!(has_exact(&ctx, "发送记录"));
        let (x0, y0, x1, y1) = bounds_of(&ctx, "发送记录");
        assert!(
            x0 >= 0.0 && x1 <= 520.5,
            "history entry outside width: {x0}..{x1}"
        );
        assert!(
            y0 >= 0.0 && y1 <= 203.0,
            "history entry belongs to Receive page above footer: {y0}..{y1}"
        );
        // Existing footer entries remain present and in their own footer region.
        for label in [SEND_FILES_LABEL, "配对手机", "扫码连接", "开始接收"] {
            assert!(has_exact(&ctx, label), "existing entry {label} must remain");
            let (_, fy0, _, fy1) = bounds_of(&ctx, label);
            assert!(
                fy0 >= 203.0 - 0.5 && fy1 <= 247.5,
                "{label} footer geometry changed: {fy0}..{fy1}"
            );
        }
        // User-directed style (2026-12-26): the history entry uses the neutral
        // white secondary surface like the nearby controls, not accent blue.
        let snapshot = target.snapshot();
        let sw = snapshot.width as usize;
        let px = (x0 as usize + 6, ((y0 + y1) / 2.0) as usize);
        let fill = snapshot.pixels[px.1 * sw + px.0] & 0x00ff_ffff;
        assert_eq!(
            fill, 0x00fb_fbfb,
            "history entry fill must be the neutral white secondary surface at {px:?}"
        );
        assert_ne!(
            fill, 0x005f_b8,
            "history entry must not keep the blue primary fill"
        );
        click(&mut ctx, &mut target, &mut app, "发送记录");
        assert_eq!(app.action, Some(ShellAction::SendHistory));
        assert!(!app.model.running);
        assert_eq!(app.model.tab, MainTab::Receive);
        assert_eq!(app.model.status_kind, StatusKind::Idle);
        assert!(app.model.message.is_empty() && app.model.notice_text.is_empty());
        assert!(!app.model.dir_text.contains("发送记录"));
        assert!(!text_of(&ctx).contains("已发送"));
    }

    #[test]
    fn three_tabs_are_visible_ordered_and_use_the_host_page_callback() {
        // Only the three locked tabs (Receive/Devices/Settings) exist; the
        // former CPUI-only fourth log tab is gone, so no "日志" label, no log
        // page copy and no log "清空" control may ever render.
        for (w, h) in [(560.0_f32, 247.0_f32), (520.0_f32, 247.0_f32)] {
            let (mut ctx, mut target, mut app) = setup(ShellModel::default(), w, h);
            render(&mut ctx, &mut target, &mut app);
            let mut last_x = -1.0;
            for tab in ["接收", "设备", "设置"] {
                assert!(has_exact(&ctx, tab), "missing tab {tab} at {w}px");
                let (x0, y0, x1, y1) = bounds_of(&ctx, tab);
                assert!(
                    x0 >= 0.0 && x1 <= w as f64 + 0.5 && y0 >= 0.0 && y1 <= 33.0,
                    "tab {tab} outside the tab bar at {w}x{h}: {x0},{y0},{x1},{y1}"
                );
                assert!(
                    x0 > last_x,
                    "tab {tab} must keep the declared left-to-right order"
                );
                last_x = x0;
            }
            assert!(
                !has_exact(&ctx, "日志"),
                "the removed log tab must not render at {w}x{h}"
            );
            assert_eq!(app.model.tab, MainTab::Receive);
            assert_eq!(app.page_calls, 0);
            let text = text_of(&ctx);
            assert!(!text.contains("宿主日志页"));
            assert!(!text.contains("清空"));
            assert_eq!(app.action, None);

            // The two host pages remain reachable through their own tabs and
            // still draw exactly once per frame through the external closure.
            click(&mut ctx, &mut target, &mut app, "设备");
            assert_eq!(app.action, Some(ShellAction::ChooseTab(MainTab::Devices)));
            assert_eq!(app.model.tab, MainTab::Devices);
            assert_eq!(app.page_calls, 1);
            assert!(text_of(&ctx).contains("外部设备页"));

            click(&mut ctx, &mut target, &mut app, "设置");
            assert_eq!(app.action, Some(ShellAction::ChooseTab(MainTab::Settings)));
            assert_eq!(app.model.tab, MainTab::Settings);
            assert_eq!(app.page_calls, 1);
            let text = text_of(&ctx);
            assert!(text.contains("外部设置页"));
            assert!(!text.contains("宿主日志页") && !text.contains("清空"));

            click(&mut ctx, &mut target, &mut app, "接收");
            assert_eq!(app.action, Some(ShellAction::ChooseTab(MainTab::Receive)));
            assert_eq!(app.model.tab, MainTab::Receive);
            assert_eq!(
                app.page_calls, 0,
                "Receive never invokes the host page callback"
            );
            assert!(text_of(&ctx).contains("未开始接收"));
            assert!(!text_of(&ctx).contains("宿主日志页"));
        }
    }
}
