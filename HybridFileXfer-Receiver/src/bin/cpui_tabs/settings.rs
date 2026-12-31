//! CPUI port of the Slint `AppWindow` settings card (常规 / 连接).
//!
//! This is a pure view plus its own draft bookkeeping. It never saves a
//! config, touches the registry, creates a shortcut, parses an IP/port,
//! changes the live rate limiter or opens a release page; the host applies
//! [`SettingsAction`] and feeds confirmed values back through
//! [`SettingsModel::refresh`]. Rendering alone never emits an action.
//!
//! Text drafts belong to the model, not to the host's persisted snapshot:
//! refreshing accepted values cannot overwrite an aggregate-limit or port
//! edit in progress. The aggregate limit is submitted only after a real
//! edit, on Enter, focus loss, switching to 常规, or
//! [`SettingsModel::leave_main_tab`] (exactly once). 端口 / IP / 连接方式 are
//! Start-time inputs: the host reads [`SettingsModel::port_text`], `ip` and
//! `mode`; this view never persists them on its own.

use cpui::{Color, Style, Theme, Ui};

const LIGHT_ACCENT: Color = Color::hex(0x005FB8);
const DARK_ACCENT: Color = Color::hex(0x4CC2FF);

const fn color(hex: u32) -> Color {
    Color::hex(hex)
}

/// The two settings groups; the app always starts on `General`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SettingsPane {
    #[default]
    General,
    Connection,
}

/// Saved appearance preference (`config.theme_mode`: 0/1/2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub(super) const fn from_config(mode: u8) -> Self {
        match mode {
            1 => Self::Light,
            2 => Self::Dark,
            _ => Self::System,
        }
    }

    pub(super) const fn config_value(self) -> u8 {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }
}

/// `mode-index`: automatic discovery is the default; `SpecifiedIp` reveals
/// the IP row. This is a view draft read by the host when Start is pressed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ConnectionMode {
    #[default]
    Auto,
    SpecifiedIp,
}

/// Slint `update-state`: 0 检查中 / 1 已是最新 / 2 有新版 / 3 正在下载 /
/// 4 出错 / 5 成功提示. Only 2..=5 render anything in the settings card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum UpdateState {
    #[default]
    Checking,
    UpToDate,
    Available,
    Downloading,
    Failed,
    Succeeded,
}

impl UpdateState {
    pub(super) const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::UpToDate,
            2 => Self::Available,
            3 => Self::Downloading,
            4 => Self::Failed,
            5 => Self::Succeeded,
            _ => Self::Checking,
        }
    }

    pub(super) const fn code(self) -> u8 {
        match self {
            Self::Checking => 0,
            Self::UpToDate => 1,
            Self::Available => 2,
            Self::Downloading => 3,
            Self::Failed => 4,
            Self::Succeeded => 5,
        }
    }

    /// Whether this state shows a row in the settings card.
    pub(super) const fn is_visible(self) -> bool {
        !matches!(self, Self::Checking | Self::UpToDate)
    }
}

/// Host-confirmed values that may be refreshed at any time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SettingsValues {
    pub theme: ThemeMode,
    pub use_system_accent: bool,
    pub tray: bool,
    pub sendto: bool,
    pub autostart: bool,
    pub speed_limit_mb: u32,
    pub port: u16,
}

impl Default for SettingsValues {
    fn default() -> Self {
        Self {
            theme: ThemeMode::System,
            use_system_accent: false,
            tray: true,
            sendto: false,
            autostart: false,
            speed_limit_mb: 0,
            port: 5740,
        }
    }
}

/// A single user intent. The host owns every side effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SettingsAction {
    /// The user chose another appearance preference; persist `theme_mode`,
    /// re-resolve injected `dark`/`accent`, then refresh `model.theme`.
    ThemeMode(ThemeMode),
    /// The user toggled 使用系统强调色. Read the system accent, save and
    /// refresh `model.use_system_accent`/appearance only when it succeeded.
    UseSystemAccent(bool),
    /// The user toggled minimize-to-tray; persist and refresh `model.tray`.
    Tray(bool),
    /// The user toggled the Explorer SendTo shortcut.
    SendTo(bool),
    /// The user toggled the Run-key autostart entry.
    Autostart(bool),
    /// The user actually edited and then submitted the aggregate limit.
    /// Payload is the raw text; the host validates it, updates config/live
    /// limiter and then publishes the accepted value in `speed_limit_mb`.
    SpeedLimit(String),
    /// The user pressed 去下载 in the visible new-version notice.
    OpenUpdate,
}

/// View state for the settings page. Construct with `Default`, then inject
/// `dark`/`accent` and call [`SettingsModel::refresh`] whenever the host's
/// confirmed snapshot changes.
#[derive(Clone, Debug)]
pub(super) struct SettingsModel {
    // ---- injected appearance (set by the host, never written by the view) ----
    /// Effective dark appearance (`false` = light).
    pub dark: bool,
    /// Effective accent fill colour, already resolved by the host (brand or
    /// the system accent). CPUI derives hover/pressed/foreground from it.
    pub accent: Color,

    // ---- host-confirmed settings (refresh these, never a typed draft) ----
    pub theme: ThemeMode,
    pub use_system_accent: bool,
    pub tray: bool,
    pub sendto: bool,
    pub autostart: bool,
    /// Accepted aggregate limit in MB/s (0 = unlimited).
    pub speed_limit_mb: u32,
    /// Accepted listen port. Display uses the private port draft.
    pub port: u16,

    // ---- pure UI state and Start-time drafts ----
    /// Selected second-level tab. Not persisted; stays General until the
    /// user actually switches it. A host refresh never resets it.
    pub pane: SettingsPane,
    /// 连接方式 draft.
    pub mode: ConnectionMode,
    /// 指定 IP draft shown only in `ConnectionMode::SpecifiedIp`.
    pub ip: String,

    // ---- update notice (state 2..=5 only) ----
    pub update_state: UpdateState,
    /// Text supplied by the host, e.g. 发现新版本 v… / 正在下载… / 错误信息.
    pub update_text: String,

    /// Single capability for the isolated host: when false, the SendTo and
    /// autostart controls stay visible but disabled and emit nothing. The
    /// pure fixture keeps them enabled.
    pub allow_system_writes: bool,

    // Drafts are private so a host refresh cannot accidentally overwrite them.
    speed_text: String,
    speed_dirty: bool,
    port_text: String,
    port_dirty: bool,
    // At most one intent is returned per frame; additional intents from the
    // same frame are delivered on following frames, never dropped.
    queued: Vec<SettingsAction>,
}

impl Default for SettingsModel {
    fn default() -> Self {
        let values = SettingsValues::default();
        Self {
            dark: false,
            accent: LIGHT_ACCENT,
            theme: values.theme,
            use_system_accent: values.use_system_accent,
            tray: values.tray,
            sendto: values.sendto,
            autostart: values.autostart,
            speed_limit_mb: values.speed_limit_mb,
            port: values.port,
            pane: SettingsPane::General,
            mode: ConnectionMode::Auto,
            ip: "192.168.1.5".to_owned(),
            update_state: UpdateState::Checking,
            update_text: String::new(),
            allow_system_writes: true,
            speed_text: values.speed_limit_mb.to_string(),
            speed_dirty: false,
            port_text: values.port.to_string(),
            port_dirty: false,
            queued: Vec::new(),
        }
    }
}

impl SettingsModel {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// A fresh model with the host's injected appearance.
    pub(super) fn with_appearance(dark: bool, accent: Color) -> Self {
        Self {
            dark,
            accent,
            ..Self::default()
        }
    }

    /// Slint's default fill accent when 使用系统强调色 is off.
    pub(super) const fn brand_accent(dark: bool) -> Color {
        if dark {
            DARK_ACCENT
        } else {
            LIGHT_ACCENT
        }
    }

    /// Inject the effective appearance, e.g. after resolving 跟随系统/浅色/深色.
    pub(super) fn set_appearance(&mut self, dark: bool, accent: Color) {
        self.dark = dark;
        self.accent = accent;
    }

    /// Publish an update-check/download result. States 0 and 1 show nothing;
    /// 2 shows the accent notice with 去下载, 3/4/5 show their status line.
    pub(super) fn set_update(&mut self, state: UpdateState, text: impl Into<String>) {
        self.update_state = state;
        self.update_text = text.into();
    }

    /// Refresh every host-confirmed value. Unsubmitted typed drafts survive.
    pub(super) fn refresh(&mut self, values: SettingsValues) {
        self.theme = values.theme;
        self.use_system_accent = values.use_system_accent;
        self.tray = values.tray;
        self.sendto = values.sendto;
        self.autostart = values.autostart;
        self.speed_limit_mb = values.speed_limit_mb;
        self.port = values.port;
        self.sync_texts();
    }

    /// Current text of the aggregate-limit field (typed draft or accepted).
    pub(super) fn speed_limit_text(&self) -> &str {
        &self.speed_text
    }

    /// The aggregate-limit draft only while the user has edited it and it
    /// has not been submitted yet.
    pub(super) fn speed_draft(&self) -> Option<&str> {
        self.speed_dirty.then_some(self.speed_text.as_str())
    }

    /// Current raw text of the port field (typed draft or accepted). This is
    /// the value the host validates when Start is pressed.
    pub(super) fn port_text(&self) -> &str {
        &self.port_text
    }

    /// Whether the port field holds an unaccepted user edit.
    pub(super) fn port_dirty(&self) -> bool {
        self.port_dirty
    }

    /// Host acknowledged a valid Start/Apply port: publish the accepted
    /// port and canonicalise the draft. Invalid input must not call this;
    /// the rejected draft then remains visible.
    pub(super) fn accept_port(&mut self, port: u16) {
        self.port = port;
        self.port_text = port.to_string();
        self.port_dirty = false;
    }

    /// Host accepted an aggregate limit (on Enter/blur/tab-leave or Apply):
    /// publish it and end the edit. On failure the host leaves
    /// `speed_limit_mb` unchanged; the next [`show`] restores that accepted
    /// value and does not resubmit anything.
    pub(super) fn accept_speed_limit(&mut self, mb: u32) {
        self.speed_limit_mb = mb;
        self.speed_text = mb.to_string();
        self.speed_dirty = false;
    }

    /// Host left the main settings tab. If the user actually typed an
    /// unsubmitted aggregate limit, return it exactly once and end the edit;
    /// every later call returns `None` until the user edits again. Pane/IP/
    /// mode and accepted toggles are untouched and never submitted here.
    pub(super) fn leave_main_tab(&mut self) -> Option<SettingsAction> {
        self.take_pending_speed().map(SettingsAction::SpeedLimit)
    }

    /// Consume every additional action emitted by the same CPUI rebuild.
    pub(super) fn drain_pending_actions(&mut self) -> Vec<SettingsAction> {
        std::mem::take(&mut self.queued)
    }

    fn take_pending_speed(&mut self) -> Option<String> {
        if !self.speed_dirty {
            return None;
        }
        self.speed_dirty = false;
        Some(self.speed_text.clone())
    }

    /// Project accepted numbers into clean text fields. Dirty drafts win;
    /// a port draft equal to the accepted port is canonicalised and cleared.
    fn sync_texts(&mut self) {
        if !self.speed_dirty {
            let accepted = self.speed_limit_mb.to_string();
            if self.speed_text != accepted {
                self.speed_text = accepted;
            }
        }
        let accepted = self.port.to_string();
        if self.port_dirty {
            if self.port_text.trim() == accepted {
                self.port_text = accepted;
                self.port_dirty = false;
            }
        } else if self.port_text != accepted {
            self.port_text = accepted;
        }
    }
}

fn secondary_text(dark: bool) -> Color {
    if dark {
        color(0xCFCFCF)
    } else {
        color(0x5F5F5F)
    }
}

fn tertiary_text(dark: bool) -> Color {
    if dark {
        color(0x9B9B9B)
    } else {
        color(0x8A8A8A)
    }
}

fn warning_color(dark: bool) -> Color {
    if dark {
        color(0xFCE100)
    } else {
        color(0x9D5D00)
    }
}

fn success_color(dark: bool) -> Color {
    if dark {
        color(0x6CCB5F)
    } else {
        color(0x0F7B0F)
    }
}

fn hover_color(dark: bool) -> Color {
    if dark {
        color(0x2E2E2E)
    } else {
        color(0xEEEEEE)
    }
}

/// HfxTheme tokens for the injected appearance. Contrasting text on the
/// accent and accent hover/pressed states come from `Theme::with_accent`.
fn settings_theme(dark: bool, accent: Color) -> Theme {
    let base = if dark { Theme::dark() } else { Theme::light() }.with_accent(accent);
    let foreground = if dark {
        color(0xFFFFFF)
    } else {
        color(0x1A1A1A)
    };
    Theme {
        background: if dark {
            color(0x202020)
        } else {
            color(0xF3F3F3)
        },
        foreground,
        surface: if dark {
            color(0x2B2B2B)
        } else {
            color(0xFBFBFB)
        },
        muted: hover_color(dark),
        muted_foreground: tertiary_text(dark),
        border: if dark {
            color(0x262626)
        } else {
            color(0xECECEC)
        },
        border_strong: if dark {
            color(0x3A3A3A)
        } else {
            color(0xE4E4E4)
        },
        secondary: if dark {
            color(0x2B2B2B)
        } else {
            color(0xFBFBFB)
        },
        secondary_foreground: foreground,
        success: success_color(dark),
        warning: warning_color(dark),
        radius: 4.0,
        radius_sm: 3.0,
        radius_lg: 10.0,
        font_size: 13.0,
        font_size_sm: 11.0,
        font_size_heading: 17.0,
        control_height: 32.0,
        ..base
    }
}

const SETTINGS_TABS: [(SettingsPane, &str); 2] = [
    (SettingsPane::General, "常规"),
    (SettingsPane::Connection, "连接"),
];
const THEME_OPTIONS: [(ThemeMode, &str); 3] = [
    (ThemeMode::System, "跟随系统"),
    (ThemeMode::Light, "浅色"),
    (ThemeMode::Dark, "深色"),
];
const MODE_OPTIONS: [(ConnectionMode, &str); 2] = [
    (ConnectionMode::Auto, "自动发现（USB / 局域网）"),
    (ConnectionMode::SpecifiedIp, "指定 IP"),
];

const THEME_LABEL: &str = "主题";
const USE_ACCENT_LABEL: &str = "使用系统强调色";
const TRAY_LABEL: &str = "关闭窗口后最小化到托盘（后台继续等待连接）";
#[cfg(feature = "formal-release")]
const SENDTO_LABEL: &str = "在右键菜单里显示「多轨快传」设备子菜单";
#[cfg(not(feature = "formal-release"))]
const SENDTO_LABEL: &str = "在右键「发送到」菜单里显示「发送到手机（CPUI 试用）」";
const RATE_LABEL: &str = "电脑总限速";
const RATE_UNIT: &str = "MB/s（0 不限速，仅本机）";
const PORT_LABEL: &str = "端口";
const MODE_LABEL: &str = "连接方式";
const IP_LABEL: &str = "IP 地址";
const IP_PLACEHOLDER: &str = "192.168.1.5";
const AUTOSTART_LABEL: &str = "开机自动启动（登录后最小化运行）";
const DOWNLOAD_LABEL: &str = "去下载";

/// Draws the settings page (常规 by default) into `ui` and returns at most
/// one intent caused by an actual user edit on this or a previous frame.
///
/// The view is rendered with an `HfxTheme`-derived CPUI theme scoped to this
/// subtree, built from the injected `model.dark` and `model.accent`; the
/// surrounding window's theme is left alone.
pub(super) fn show(ui: &mut Ui<'_>, model: &mut SettingsModel) -> Option<SettingsAction> {
    let theme = settings_theme(model.dark, model.accent);
    ui.with_theme(theme, |ui| render(ui, model))
}

fn render(ui: &mut Ui<'_>, model: &mut SettingsModel) -> Option<SettingsAction> {
    model.sync_texts();
    let mut actions = std::mem::take(&mut model.queued);
    // The aggregate-limit field exists only on 连接. Reaching any frame that
    // cannot show it while it still holds an unsubmitted real edit flushes
    // that edit once instead of losing it.
    if model.pane != SettingsPane::Connection {
        if let Some(text) = model.take_pending_speed() {
            actions.push(SettingsAction::SpeedLimit(text));
        }
    }

    let dark = model.dark;
    let t = ui.theme();
    let text2 = secondary_text(dark);
    let text3 = tertiary_text(dark);
    // Floors measured from the locked Slint round-3 offscreen pages: the
    // 常规 card's border spans y=45..176 (132 px) while 连接 spans y=45..190
    // (146 px). CPUI's natural content height is 128 / 142 px, so a single
    // 146 px floor over-stretches 常规 by 14 px. Keep a floor per pane and
    // let taller content (指定 IP row, update notice) still grow the card.
    let min_card_height = match model.pane {
        SettingsPane::General => 132,
        SettingsPane::Connection => 146,
    };
    let card = Style::column()
        .w_fill()
        .min_h(min_card_height)
        .bg(t.surface)
        .rounded(10)
        .border(1, t.border)
        .shadow(8, 2, color(0x101828).alpha(16.0 / 255.0));

    ui.scroll().w_fill().h_fill().children(|ui| {
        ui.container(Style::column().w_fill().p(12).gap(9))
            .children(|ui| {
                ui.container(card).children(|ui| {
                    ui.container(Style::column().w_fill().pl(14).pr(14).pt(10).pb(10).gap(4))
                        .children(|ui| {
                            // Second-level tabs: 72x26, 12px, accent underline. CPUI's
                            // line tabs give the keyboard/accessible tab-list behaviour;
                            // the scoped tokens reproduce the baseline metrics.
                            let previous = model.pane;
                            let mut tab_theme = t;
                            tab_theme.control_height = 26.0;
                            tab_theme.font_size = 12.0;
                            tab_theme.spacing = 16.0;
                            tab_theme.radius_sm = 4.0;
                            tab_theme.foreground = t.accent;
                            tab_theme.muted_foreground = text2;
                            let tabs = ui.with_theme(tab_theme, |ui| {
                                ui.tabs(&mut model.pane, &SETTINGS_TABS).line().response()
                            });
                            if tabs.changed() && previous == SettingsPane::Connection {
                                if let Some(text) = model.take_pending_speed() {
                                    actions.push(SettingsAction::SpeedLimit(text));
                                }
                            }

                            match model.pane {
                                SettingsPane::General => general(ui, model, &mut actions, text2),
                                SettingsPane::Connection => {
                                    connection(ui, model, &mut actions, text2, text3)
                                }
                            }
                            update_notice(ui, model, &mut actions);
                        });
                });
            });
    });

    if actions.is_empty() {
        None
    } else {
        let first = actions.remove(0);
        model.queued = actions;
        Some(first)
    }
}

/// 常规: 主题, 使用系统强调色, 关闭窗口后最小化到托盘, 发送到菜单.
fn general(
    ui: &mut Ui<'_>,
    model: &mut SettingsModel,
    actions: &mut Vec<SettingsAction>,
    text2: Color,
) {
    ui.container(Style::column().w_fill().gap(5))
        .children(|ui| {
            ui.container(Style::row().w_fill().h(32).gap(10).items_center())
                .children(|ui| {
                    ui.text(THEME_LABEL).text_size(12).text_color(text2);
                    // Persisted/system settings are projections of host-confirmed
                    // state: edit a copy and only report the intent.
                    let mut theme = model.theme;
                    if ui.select(&mut theme, &THEME_OPTIONS).w(150).changed() {
                        actions.push(SettingsAction::ThemeMode(theme));
                    }
                    let mut use_accent = model.use_system_accent;
                    if ui.checkbox(&mut use_accent, USE_ACCENT_LABEL).changed() {
                        actions.push(SettingsAction::UseSystemAccent(use_accent));
                    }
                    ui.spacer();
                });

            let mut tray = model.tray;
            if ui.checkbox(&mut tray, TRAY_LABEL).changed() {
                actions.push(SettingsAction::Tray(tray));
            }

            let mut sendto = model.sendto;
            if ui
                .checkbox(&mut sendto, SENDTO_LABEL)
                .disabled(!model.allow_system_writes)
                .changed()
            {
                actions.push(SettingsAction::SendTo(sendto));
            }
        });
}

/// 连接: 电脑总限速, 端口, 连接方式, optional IP row, 开机自动启动.
fn connection(
    ui: &mut Ui<'_>,
    model: &mut SettingsModel,
    actions: &mut Vec<SettingsAction>,
    text2: Color,
    text3: Color,
) {
    ui.container(Style::column().w_fill().gap(5))
        .children(|ui| {
            // ---- aggregate limit: commit on Enter or blur only after a real edit ----
            ui.container(Style::row().w_fill().h(32).gap(10).items_center())
                .children(|ui| {
                    ui.text(RATE_LABEL).text_size(12).text_color(text2);
                    let response = ui
                        .text_input(&mut model.speed_text)
                        .placeholder("0")
                        .w(64)
                        .response();
                    // CPUI reports `changed` only for user edits (typing, paste,
                    // deletion, accessibility edits), never for model updates.
                    if response.changed() {
                        model.speed_dirty = true;
                    }
                    if response.submitted() {
                        // Enter ends editing, as Slint's limit-edit.clear-focus().
                        ui.clear_focus();
                        if let Some(text) = model.take_pending_speed() {
                            actions.push(SettingsAction::SpeedLimit(text));
                        }
                    } else if response.lost_focus() {
                        if let Some(text) = model.take_pending_speed() {
                            actions.push(SettingsAction::SpeedLimit(text));
                        }
                    }
                    ui.text(RATE_UNIT)
                        .text_size(11)
                        .text_color(text3)
                        .truncate()
                        .w_fill();
                });

            // ---- port / connection mode ----
            ui.container(Style::row().w_fill().h(32).gap(10).items_center())
                .children(|ui| {
                    ui.text(PORT_LABEL).text_size(12).text_color(text2);
                    let response = ui.text_input(&mut model.port_text).w(110).response();
                    if response.changed() {
                        // Never submitted from this field: the host validates the
                        // effective port only when the user presses Start.
                        model.port_dirty = true;
                    }
                    ui.text(MODE_LABEL).text_size(12).text_color(text2);
                    // mode is view input: the selection is kept locally for Start.
                    // 204 px, not the baseline's 200: CPUI's select spends 12 px
                    // padding per side + a 10 px chevron + two 8 px gaps, leaving
                    // only 150 px for text at w(200). The first option's raw font
                    // advances total 152.48 px (msyh.ttc CJK 9×13 + Segoe UI
                    // “USB / ” 35.48), rounded up to 153 px, so 200 px elided the
                    // tail into “局域网…”. Four extra pixels give it 154 px and keep
                    // the whole label visible; rows and spacing are unchanged.
                    let _ = ui.select(&mut model.mode, &MODE_OPTIONS).w(204).changed();
                    ui.spacer();
                });

            // 指定 IP only exists in 指定 IP mode (not merely hidden).
            if model.mode == ConnectionMode::SpecifiedIp {
                ui.container(Style::row().w_fill().h(32).gap(10).items_center())
                    .children(|ui| {
                        ui.text(IP_LABEL).text_size(12).text_color(text2);
                        let _ = ui
                            .text_input(&mut model.ip)
                            .placeholder(IP_PLACEHOLDER)
                            .w_fill()
                            .response();
                    });
            }

            let mut autostart = model.autostart;
            if ui
                .checkbox(&mut autostart, AUTOSTART_LABEL)
                .disabled(!model.allow_system_writes)
                .changed()
            {
                actions.push(SettingsAction::Autostart(autostart));
            }
        });
}

/// 更新提示（有才出现）, states 2..=5, visible on both settings tabs.
fn update_notice(ui: &mut Ui<'_>, model: &SettingsModel, actions: &mut Vec<SettingsAction>) {
    let t = ui.theme();
    match model.update_state {
        UpdateState::Checking | UpdateState::UpToDate => {}
        UpdateState::Available => {
            ui.container(Style::row().w_fill().h(32).gap(8).items_center())
                .children(|ui| {
                    ui.container(Style::row().w(8).h(8).rounded(4).bg(t.accent))
                        .children(|_| {});
                    ui.text(model.update_text.as_str())
                        .text_size(12)
                        .text_color(t.accent)
                        .truncate()
                        .w_fill();
                    if ui.button(DOWNLOAD_LABEL).outline().clicked() {
                        actions.push(SettingsAction::OpenUpdate);
                    }
                });
        }
        UpdateState::Downloading => {
            ui.text(model.update_text.as_str())
                .text_size(12)
                .text_color(t.accent)
                .w_fill();
        }
        UpdateState::Failed => {
            ui.text(model.update_text.as_str())
                .text_size(11)
                .text_color(warning_color(model.dark))
                .w_fill();
        }
        UpdateState::Succeeded => {
            ui.text(model.update_text.as_str())
                .text_size(11)
                .text_color(success_color(model.dark))
                .truncate()
                .w_fill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accepted() -> SettingsValues {
        SettingsValues::default()
    }

    #[test]
    fn defaults_are_general_with_baseline_text_and_injected_appearance() {
        let mut model = SettingsModel::default();
        assert_eq!(model.pane, SettingsPane::General);
        assert_eq!(model.theme, ThemeMode::System);
        assert!(!model.use_system_accent);
        assert!(model.tray && !model.sendto && !model.autostart);
        assert!(
            model.allow_system_writes,
            "pure fixture keeps full controls"
        );
        assert_eq!(model.mode, ConnectionMode::Auto);
        assert_eq!(model.port_text(), "5740");
        assert_eq!(model.ip, "192.168.1.5");
        assert_eq!(model.speed_limit_text(), "0");
        assert_eq!(model.speed_draft(), None);
        assert!(!model.port_dirty());
        assert_eq!(model.update_state, UpdateState::Checking);
        assert!(!model.update_state.is_visible());
        assert!(!model.dark);
        assert_eq!(model.accent, LIGHT_ACCENT);

        model.set_appearance(true, color(0x66CCFF));
        assert!(model.dark);
        let theme = settings_theme(true, color(0x66CCFF));
        assert!(theme.is_dark());
        assert_eq!(theme.accent, color(0x66CCFF));
        assert_eq!(theme.surface, color(0x2B2B2B));
        assert_ne!(theme.accent_hover, theme.accent);
        let light = settings_theme(false, color(0x16A34A));
        assert!(!light.is_dark());
        assert_eq!(light.accent, color(0x16A34A));
        assert_eq!(light.surface, color(0xFBFBFB));
        assert_eq!(SettingsModel::brand_accent(true), DARK_ACCENT);
        assert_eq!(SettingsModel::brand_accent(false), LIGHT_ACCENT);
    }

    #[test]
    fn refresh_updates_confirmed_values_but_never_overwrites_drafts() {
        let mut model = SettingsModel::default();
        model.pane = SettingsPane::Connection;
        model.mode = ConnectionMode::SpecifiedIp;
        model.ip = "10.0.0.7".to_owned();
        // User typed these; nothing has been submitted or accepted yet.
        model.speed_text = "25".to_owned();
        model.speed_dirty = true;
        model.port_text = "6000".to_owned();
        model.port_dirty = true;

        model.refresh(SettingsValues {
            theme: ThemeMode::Dark,
            use_system_accent: true,
            tray: false,
            sendto: true,
            autostart: true,
            speed_limit_mb: 40,
            port: 6001,
        });
        // Confirmed fields follow the host snapshot.
        assert_eq!(model.theme, ThemeMode::Dark);
        assert!(model.use_system_accent && model.sendto && model.autostart);
        assert!(!model.tray);
        assert_eq!(model.speed_limit_mb, 40);
        assert_eq!(model.port, 6001);
        // Drafts, pane and Start-time inputs survive untouched.
        assert_eq!(model.speed_limit_text(), "25");
        assert_eq!(model.speed_draft(), Some("25"));
        assert_eq!(model.port_text(), "6000");
        assert!(model.port_dirty());
        assert_eq!(model.pane, SettingsPane::Connection);
        assert_eq!(model.mode, ConnectionMode::SpecifiedIp);
        assert_eq!(model.ip, "10.0.0.7");

        // Host acknowledged the typed port: it becomes canonical and clean.
        model.accept_port(6000);
        assert_eq!(model.port, 6000);
        assert_eq!(model.port_text(), "6000");
        assert!(!model.port_dirty());
        // The accepted limit replaces the draft only after acceptance.
        model.accept_speed_limit(25);
        assert_eq!(model.speed_limit_text(), "25");
        assert_eq!(model.speed_draft(), None);

        // Clean fields now follow later confirmed refreshes.
        model.refresh(SettingsValues {
            speed_limit_mb: 40,
            port: 6001,
            ..accepted()
        });
        assert_eq!(model.speed_limit_text(), "40");
        assert_eq!(model.port_text(), "6001");
    }

    #[test]
    fn failed_or_unaccepted_edit_keeps_displaying_and_never_self_submits() {
        let mut model = SettingsModel::default();
        model.speed_text = "bogus".to_owned();
        model.speed_dirty = true;
        model.port_text = "not-a-port".to_owned();
        model.port_dirty = true;
        // A stale/old accepted snapshot cannot clobber the rejected draft.
        model.refresh(accepted());
        assert_eq!(model.speed_limit_text(), "bogus");
        assert_eq!(model.port_text(), "not-a-port");
        assert!(model.port_dirty());
        // The edit really is submitted once (the raw text is host-validated);
        // a failed save leaves the old accepted limit, so the next show's sync
        // restores it and nothing is resubmitted.
        assert_eq!(
            model.leave_main_tab(),
            Some(SettingsAction::SpeedLimit("bogus".to_owned()))
        );
        model.sync_texts();
        assert_eq!(model.speed_limit_text(), "0");
        assert_eq!(model.speed_draft(), None);
        assert_eq!(model.leave_main_tab(), None);
        // Port stays as typed until a valid Start accepts it.
        model.sync_texts();
        assert_eq!(model.port_text(), "not-a-port");
        model.accept_port(6000);
        assert_eq!(model.port_text(), "6000");
        assert!(!model.port_dirty());
    }

    #[test]
    fn leaving_the_main_tab_submits_an_actual_speed_edit_exactly_once() {
        let mut model = SettingsModel::default();
        assert_eq!(model.leave_main_tab(), None, "nothing was edited");
        model.pane = SettingsPane::Connection;
        model.speed_text = " 30 ".to_owned();
        model.speed_dirty = true;
        model.refresh(SettingsValues {
            speed_limit_mb: 7,
            ..accepted()
        });
        assert_eq!(model.speed_draft(), Some(" 30 "), "refresh kept the draft");
        assert_eq!(
            model.leave_main_tab(),
            Some(SettingsAction::SpeedLimit(" 30 ".to_owned())),
            "raw typed text is returned for host validation"
        );
        assert_eq!(model.leave_main_tab(), None, "must not submit twice");
        assert_eq!(model.pane, SettingsPane::Connection);
        // A second actual edit is a new submission.
        model.speed_text = "31".to_owned();
        model.speed_dirty = true;
        assert_eq!(
            model.leave_main_tab(),
            Some(SettingsAction::SpeedLimit("31".to_owned()))
        );
        assert_eq!(model.leave_main_tab(), None);
    }

    #[test]
    fn state_codes_match_the_slint_fixture() {
        for code in 0..=5u8 {
            assert_eq!(UpdateState::from_code(code).code(), code);
        }
        assert_eq!(UpdateState::from_code(99), UpdateState::Checking);
        for state in [
            UpdateState::Checking,
            UpdateState::UpToDate,
            UpdateState::Available,
            UpdateState::Downloading,
            UpdateState::Failed,
            UpdateState::Succeeded,
        ] {
            assert_eq!(state.is_visible(), state.code() >= 2);
        }
        for (mode, code) in [
            (ThemeMode::System, 0),
            (ThemeMode::Light, 1),
            (ThemeMode::Dark, 2),
        ] {
            assert_eq!(mode.config_value(), code);
            assert_eq!(ThemeMode::from_config(code), mode);
        }
        assert_eq!(ThemeMode::from_config(9), ThemeMode::System);
    }

    // ---- compact offscreen harness: real CPUI pointer events, no window ----

    use cpui::{App, Context, Offscreen, Theme};

    struct Harness {
        model: SettingsModel,
        action: Option<SettingsAction>,
    }

    impl App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(action) = show(ui, &mut self.model) {
                self.action = Some(action);
            }
        }
    }

    fn fixture(model: SettingsModel) -> (Context, Offscreen, Harness) {
        let target = Offscreen::new(560.0, 360.0, 1.0).expect("CPUI Offscreen needs a usable font");
        let ctx = Context::new(Theme::light());
        let app = Harness {
            model,
            action: None,
        };
        (ctx, target, app)
    }

    fn text_of(ctx: &Context) -> String {
        ctx.accessibility()
            .nodes
            .iter()
            .flat_map(|(_, node)| [node.label(), node.value()])
            .flatten()
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn centre_of(ctx: &Context, label: &str) -> (f32, f32) {
        let (_, node) = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, node)| node.label() == Some(label) || node.value() == Some(label))
            .unwrap_or_else(|| panic!("no accessible node labelled {label}"));
        let bounds = node.bounds().expect("accessible bounds");
        (
            (bounds.x0 + bounds.x1) as f32 / 2.0,
            (bounds.y0 + bounds.y1) as f32 / 2.0,
        )
    }

    /// A real pointer click: press alone must not act; release acts; settle.
    fn click(ctx: &mut Context, target: &mut Offscreen, app: &mut Harness, label: &str) {
        let at = centre_of(ctx, label);
        app.action = None;
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(target, app);
        assert_eq!(app.action, None, "a press alone must not act on {label}");
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.frame(target, app);
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.frame(target, app);
    }

    #[test]
    fn offscreen_general_default_tabs_and_update_emit_only_on_user_action() {
        let (mut ctx, mut target, mut app) = fixture(SettingsModel::default());
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.action, None, "rendering must not emit an intent");
        let text = text_of(&ctx);
        for shown in [
            THEME_LABEL,
            "跟随系统",
            USE_ACCENT_LABEL,
            TRAY_LABEL,
            SENDTO_LABEL,
        ] {
            assert!(text.contains(shown), "常规 must show {shown}: {text}");
        }
        for hidden in [
            RATE_LABEL,
            RATE_UNIT,
            PORT_LABEL,
            AUTOSTART_LABEL,
            DOWNLOAD_LABEL,
        ] {
            assert!(
                !text.contains(hidden),
                "常规 must not show {hidden}: {text}"
            );
        }

        // Host-owned toggles report the new value but are not optimistically mutated.
        click(&mut ctx, &mut target, &mut app, TRAY_LABEL);
        assert_eq!(app.action, Some(SettingsAction::Tray(false)));
        assert!(
            app.model.tray,
            "the host publishes the confirmed tray value"
        );
        click(&mut ctx, &mut target, &mut app, SENDTO_LABEL);
        assert_eq!(app.action, Some(SettingsAction::SendTo(true)));
        assert!(!app.model.sendto);

        // New version notice: visible with an action button, never auto-clicks.
        let message = "发现新版本 v9.9.9（当前 v3.9.2）";
        app.model.set_update(UpdateState::Available, message);
        app.action = None;
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.action, None, "showing an update is passive");
        let text = text_of(&ctx);
        assert!(
            text.contains(message) && text.contains(DOWNLOAD_LABEL),
            "{text}"
        );
        click(&mut ctx, &mut target, &mut app, DOWNLOAD_LABEL);
        assert_eq!(app.action, Some(SettingsAction::OpenUpdate));
        assert_eq!(app.model.update_state, UpdateState::Available);

        // 连接 holds rate/port/mode/autostart; the notice stays visible too.
        click(&mut ctx, &mut target, &mut app, "连接");
        assert_eq!(app.model.pane, SettingsPane::Connection);
        assert_eq!(app.action, None, "switching tabs is not a settings submit");
        let text = text_of(&ctx);
        for shown in [
            RATE_LABEL,
            RATE_UNIT,
            PORT_LABEL,
            MODE_LABEL,
            "自动发现（USB / 局域网）",
            AUTOSTART_LABEL,
            message,
        ] {
            assert!(text.contains(shown), "连接 must show {shown}: {text}");
        }
        assert!(
            !text.contains(TRAY_LABEL),
            "常规 content must be gone: {text}"
        );
        assert_eq!(app.model.mode, ConnectionMode::Auto);
        assert!(!text.contains(IP_LABEL), "自动发现 has no IP row: {text}");

        click(&mut ctx, &mut target, &mut app, AUTOSTART_LABEL);
        assert_eq!(app.action, Some(SettingsAction::Autostart(true)));
        assert!(
            !app.model.autostart,
            "autostart is the host's system action"
        );
    }

    #[test]
    fn offscreen_isolated_capability_keeps_system_controls_visible_but_inert() {
        let mut model = SettingsModel::default();
        model.allow_system_writes = false;
        let (mut ctx, mut target, mut app) = fixture(model);
        ctx.frame(&mut target, &mut app);
        let text = text_of(&ctx);
        assert!(
            text.contains(SENDTO_LABEL),
            "SendTo stays visible when disabled: {text}"
        );
        assert!(text.contains("常规"), "tabs stay visible: {text}");
        click(&mut ctx, &mut target, &mut app, SENDTO_LABEL);
        assert_eq!(app.action, None, "disabled SendTo emits nothing");
        assert!(!app.model.sendto);

        click(&mut ctx, &mut target, &mut app, "连接");
        assert_eq!(app.model.pane, SettingsPane::Connection);
        assert_eq!(app.action, None);
        let text = text_of(&ctx);
        assert!(
            text.contains(AUTOSTART_LABEL),
            "autostart stays visible: {text}"
        );
        click(&mut ctx, &mut target, &mut app, AUTOSTART_LABEL);
        assert_eq!(app.action, None, "disabled autostart emits nothing");
        assert!(!app.model.autostart);
    }

    #[test]
    fn offscreen_update_notice_is_visible_only_for_states_two_to_five() {
        let message = "版本提示 v9.9.9";
        for (state, visible) in [
            (UpdateState::Checking, false),
            (UpdateState::UpToDate, false),
            (UpdateState::Available, true),
            (UpdateState::Downloading, true),
            (UpdateState::Failed, true),
            (UpdateState::Succeeded, true),
        ] {
            let mut model = SettingsModel::default();
            model.set_update(state, message);
            let (mut ctx, mut target, mut app) = fixture(model);
            ctx.frame(&mut target, &mut app);
            let text = text_of(&ctx);
            assert_eq!(text.contains(message), visible, "state {state:?}: {text}");
            assert_eq!(
                text.contains(DOWNLOAD_LABEL),
                state == UpdateState::Available,
                "去下载 belongs only to 有新版: {state:?}: {text}"
            );
            assert_eq!(app.action, None, "a visible notice never clicks itself");
        }
        let mut dark = SettingsModel::with_appearance(true, color(0x66CCFF));
        dark.set_update(UpdateState::Available, message);
        let (mut ctx, mut target, mut app) = fixture(dark);
        ctx.frame(&mut target, &mut app);
        let text = text_of(&ctx);
        assert!(
            text.contains(message) && text.contains(DOWNLOAD_LABEL),
            "dark: {text}"
        );
    }
}
