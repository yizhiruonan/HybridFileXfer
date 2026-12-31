//! Pure CPUI projection of the locked tabbed Slint snapshot's PushWindow.
//!
//! Visual reference: C:/HFX/hfx-integ ui/app.slint blob
//! a19276c53fc0da2abbc2919beec40a72d9332f3f, HfxTheme (34-142),
//! PushDevice/PushTextButton/PhoneGlyph/CheckGlyph (3075-3159) and PushWindow
//! (3161-3725). Reachable host states were read from gui_slint.rs 4340-4398
//! (new batch versus auto-send) and 4401-4704 (choose, sending, done, visible
//! failure/cancellation, hidden success). This is not the old receiver UI.
//!
//! Boundary of this module:
//! - It never touches pending/queue/transfer/control APIs, spawns no thread,
//!   timer, network task or CPUI app, and never starts, cancels or completes a
//!   transfer. It returns CPUI user intents only.
//! - All real state, formatted copy, progress, sweep position and auto-close
//!   timing are supplied by the host. No countdown or animation clock lives
//!   here. Repainting/hiding/closing the window remains host work.
//! - There is deliberately no auto-select/auto-send for a sole target. A row
//!   click only toggles selection; the row Send button or the enabled
//!   send-selected button is required to emit a send intent.
//! - Success is rendered only for PickerOutcome::VerifiedSuccess, which the
//!   host may supply only after its own explicit verification. Percent, fill,
//!   bytes or a 100-percent-looking progress line never create that outcome.
//!   As in PushWindow, VerifiedSuccess has no Close button: the legacy host
//!   hides that screen immediately. Failed and Cancelled stay visible, with
//!   their reason/detail and Close button, until the host dismisses them.
//! - After CancelSend the view stays on the Sending screen and returns an
//!   intent; only a host-supplied Cancelled outcome changes the screen. The
//!   legacy hidden-window / immediate local cancellation is not reproduced.
//!
//! Host contract for selection:
//! - round is the host's unique batch/round id (for example pending
//!   generation plus a new value for every picker batch). Changing round
//!   clears local selection; within one round selection survives renames,
//!   status changes, reordering and unrelated row churn by exact SessionKey.
//! - SessionKey is the complete opaque session key. It is never truncated,
//!   trimmed or parsed. Blank keys are ignored. Exact duplicate rows render
//!   the first occurrence only. A selected key removed from the Choose list is
//!   pruned immediately and must be selected again if it returns in that round.
//! - Toggle is returned after the view has already updated its own selection;
//!   the host must not apply it a second time. SendOne/SendSelected carry the
//!   round current for that rendered frame. SendSelected keys are unique and in
//!   snapshot display order.
//! - Cancel (Choose footer) and Close (Failed/Cancelled result) mean dismiss
//!   this picker/result UI only. They are never cancel-send. Retry only asks
//!   the host for a fresh device snapshot. CancelSend asks the host to route
//!   cancellation for this round through its own guarded path.

use std::collections::HashSet;

use cpui::{Align, Color, LineCap, LineJoin, Painter, Path, Rect, Sizing, StrokeStyle, Style, Ui};

/// PushWindow preferred-width in logical pixels.
pub const PICKER_WINDOW_WIDTH: f32 = 420.0;

const TOP_SPACE: f32 = 14.0;
const HEADER_HEIGHT: f32 = 40.0;
const AFTER_HEADER: f32 = 12.0;
const DIVIDER_HEIGHT: f32 = 1.0;
const AFTER_DIVIDER: f32 = 6.0;
const DEVICE_ROW_HEIGHT: f32 = 56.0;
const EMPTY_LIST_HEIGHT: f32 = 76.0;
const EMPTY_HINT_HEIGHT: f32 = 44.0;
const EMPTY_RETRY_WIDTH: f32 = 56.0;
const BEFORE_FOOTER: f32 = 8.0;
const FOOTER_HEIGHT: f32 = 32.0;
const BOTTOM_SPACE: f32 = 12.0;
const FOOTER_BUTTON_WIDTH: f32 = 148.0;
const CANCEL_BUTTON_WIDTH: f32 = 60.0;
const CANCEL_SEND_WIDTH: f32 = 76.0;
const BAR_HEIGHT: f32 = 15.0;
const STEP_ZERO_CHROME: f32 = TOP_SPACE
    + HEADER_HEIGHT
    + AFTER_HEADER
    + DIVIDER_HEIGHT
    + AFTER_DIVIDER
    + BEFORE_FOOTER
    + FOOTER_HEIGHT
    + BOTTOM_SPACE;
const SENDING_HEIGHT: f32 = 214.0;
const RESULT_BASE_HEIGHT: f32 = 95.0;
const RESULT_DETAIL_HEIGHT: f32 = 155.0;

const EMPTY_HINT: &str = "还没有手机连接，插上数据线或连同一个 Wi-Fi 就自动出现";

const STAGE_CHOOSE: u8 = 0;
const STAGE_SENDING: u8 = 1;
const STAGE_RESULT: u8 = 2;

const OUTCOME_SUCCESS: u8 = 0;
const OUTCOME_FAILED: u8 = 1;
const OUTCOME_CANCELLED: u8 = 2;

/// Complete host session identity. Compared and emitted verbatim.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionKey(String);

impl SessionKey {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }

    /// Only an all-blank key is unusable. Surrounding spaces in a non-blank key
    /// are part of the identity and are never normalized away.
    pub fn is_valid(&self) -> bool {
        !self.0.trim().is_empty()
    }
}

impl From<&str> for SessionKey {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for SessionKey {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl AsRef<str> for SessionKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One device row supplied by the host. Selected state is view-owned and is
/// intentionally absent here so a stale host boolean cannot disagree with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerDevice {
    pub key: SessionKey,
    pub name: String,
    pub status: String,
}

impl PickerDevice {
    pub fn new(
        key: impl Into<SessionKey>,
        name: impl Into<String>,
        status: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            name: name.into(),
            status: status.into(),
        }
    }
}

/// Presentation data for the Sending screen. All text is already formatted by
/// the host. fill and flow are clamped for painting only; neither is evidence
/// of completion and percent_text/progress_text are rendered verbatim.
#[derive(Clone, Debug, PartialEq)]
pub struct PickerProgress {
    pub target_name: String,
    pub file_name: String,
    pub percent_text: String,
    pub progress_text: String,
    pub fill: f32,
    /// Host-driven position 0..=1 of the 100px sweep highlight. The view never
    /// advances it or requests a repaint.
    pub flow: f32,
    pub indeterminate: bool,
}

impl Default for PickerProgress {
    fn default() -> Self {
        Self {
            target_name: String::new(),
            file_name: String::new(),
            percent_text: String::new(),
            progress_text: String::new(),
            fill: 0.0,
            flow: 0.0,
            indeterminate: false,
        }
    }
}

/// Explicit outcome asserted by the host. No variant is derived in this file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerOutcome {
    /// Host-verified completed delivery. Supply only after the host transfer
    /// layer has explicit confirmation for the whole batch; never from fill,
    /// bytes, percent text or the fact that a queue looks empty.
    VerifiedSuccess { target_name: String },
    /// Host-asserted failure. reason is shown in the danger color.
    Failed { reason: String },
    /// Host-asserted user cancellation. detail is the grey already-sent line
    /// (it may be empty) and is not an error reason.
    Cancelled { detail: String },
}

/// Which PushWindow screen the host asserts for this round.
#[derive(Clone, Debug, PartialEq)]
pub enum PickerStage {
    /// Step 0: choose target(s); devices may be empty.
    Choose { devices: Vec<PickerDevice> },
    /// Step 1: in progress, only CancelSend is offered.
    Sending(PickerProgress),
    /// Step 2: explicit result supplied by the host.
    Result(PickerOutcome),
}

/// Host-owned state for one rendered frame.
#[derive(Clone, Debug, PartialEq)]
pub struct PickerSnapshot {
    /// Unique host round/generation. Every intent echoes this exact value.
    pub round: u64,
    /// Host-formatted subtitle, for example "3 个文件 · 128.4 MB".
    pub summary: String,
    pub stage: PickerStage,
}

impl PickerSnapshot {
    pub fn choose(round: u64, summary: impl Into<String>, devices: Vec<PickerDevice>) -> Self {
        Self {
            round,
            summary: summary.into(),
            stage: PickerStage::Choose { devices },
        }
    }

    pub fn sending(round: u64, summary: impl Into<String>, progress: PickerProgress) -> Self {
        Self {
            round,
            summary: summary.into(),
            stage: PickerStage::Sending(progress),
        }
    }

    pub fn result(round: u64, summary: impl Into<String>, outcome: PickerOutcome) -> Self {
        Self {
            round,
            summary: summary.into(),
            stage: PickerStage::Result(outcome),
        }
    }
}

/// User intent returned to the host, always for the rendered round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerIntent {
    /// Row checkbox/row was activated. The view has already toggled this key
    /// in its own selection; the host must not toggle it again.
    Toggle { round: u64, key: SessionKey },
    /// A row's right-hand Send button was released: send only this full key.
    /// Selection is not toggled by this gesture.
    SendOne { round: u64, key: SessionKey },
    /// The enabled send-selected button was released. Keys are unique and in
    /// snapshot display order. The view never emits this with zero keys.
    SendSelected { round: u64, keys: Vec<SessionKey> },
    /// Choose footer Cancel: dismiss only the picker; never cancel transfers
    /// or mutate the queue.
    Cancel { round: u64 },
    /// Empty-list Retry: ask the host to refresh its device source only.
    Retry { round: u64 },
    /// Sending-screen CancelSend: request guarded cancellation of this round.
    /// No local state changes and no cancellation API is called here.
    CancelSend { round: u64 },
    /// Close on an explicit Failed/Cancelled result: dismiss this result UI
    /// only; never cancel a transfer and never dismiss silently by timer.
    Close { round: u64 },
}

/// Host-supplied colors. Defaults are the locked HfxTheme light tokens used by
/// PushWindow; hosts choosing dark mode pass PickerTheme::dark() or override.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PickerTheme {
    pub surface: Color,
    pub text: Color,
    pub text_2: Color,
    pub text_3: Color,
    /// HfxTheme.text-deep, the default PhoneGlyph tint.
    pub text_deep: Color,
    /// Main primary accent used by the CPUI chooser action buttons and
    /// selected checkboxes (brand blue, matching the main CPUI controls).
    pub accent: Color,
    pub accent_hover: Color,
    /// HfxTheme.on-accent: white text/check on accent in light, black in dark.
    pub on_accent: Color,
    pub success: Color,
    pub success_2: Color,
    pub danger: Color,
    /// HfxTheme.border: the 1px divider.
    pub border: Color,
    /// HfxTheme.divider-soft: also the disabled send-all fill in PushWindow.
    pub divider_soft: Color,
    /// HfxTheme.border-strong-3/-5 and the progress bar border.
    pub border_strong: Color,
    pub hover_surface: Color,
    pub hover_2: Color,
    pub sunken: Color,
    pub track: Color,
}

impl PickerTheme {
    pub const fn for_dark(dark: bool) -> Self {
        if dark {
            Self::dark()
        } else {
            Self::light()
        }
    }

    /// Exact HfxTheme light values from the locked snapshot.
    pub const fn light() -> Self {
        Self {
            surface: Color::hex(0xFBFBFB),
            text: Color::hex(0x1A1A1A),
            text_2: Color::hex(0x5F5F5F),
            text_3: Color::hex(0x8A8A8A),
            text_deep: Color::hex(0x1A1A1A),
            accent: Color::hex(0x005F_B8),
            accent_hover: Color::hex(0x0053_A3),
            on_accent: Color::hex(0xFFFFFF),
            success: Color::hex(0x0F7B0F),
            success_2: Color::hex(0x0E6E0E),
            danger: Color::hex(0xC42B1C),
            border: Color::hex(0xECECEC),
            divider_soft: Color::hex(0xECECEC),
            border_strong: Color::hex(0xE4E4E4),
            hover_surface: Color::hex(0xEEEEEE),
            hover_2: Color::hex(0xEEEEEE),
            sunken: Color::hex(0xEEEEEE),
            track: Color::hex(0xE4E4E4),
        }
    }

    /// Exact HfxTheme dark values from the locked snapshot (system accent off).
    pub const fn dark() -> Self {
        Self {
            surface: Color::hex(0x2B2B2B),
            text: Color::hex(0xFFFFFF),
            text_2: Color::hex(0xCFCFCF),
            text_3: Color::hex(0x9B9B9B),
            text_deep: Color::hex(0xFFFFFF),
            accent: Color::hex(0x4CC2_FF),
            accent_hover: Color::hex(0x6CCB_FF),
            on_accent: Color::hex(0x000000),
            success: Color::hex(0x6CCB5F),
            success_2: Color::hex(0x5CB84F),
            danger: Color::hex(0xFF99A4),
            border: Color::hex(0x262626),
            divider_soft: Color::hex(0x262626),
            border_strong: Color::hex(0x3A3A3A),
            hover_surface: Color::hex(0x2E2E2E),
            hover_2: Color::hex(0x2E2E2E),
            sunken: Color::hex(0x1C1C1C),
            track: Color::hex(0x3A3A3A),
        }
    }
}

impl Default for PickerTheme {
    fn default() -> Self {
        Self::light()
    }
}

/// Number of rows the Choose screen draws: valid full keys only, exact
/// duplicates keep the first occurrence. Other screens draw no device rows.
pub fn displayed_rows(snapshot: &PickerSnapshot) -> usize {
    match &snapshot.stage {
        PickerStage::Choose { devices } => unique_devices(devices).len(),
        PickerStage::Sending(_) | PickerStage::Result(_) => 0,
    }
}

/// Host applies this as the preferred content height. It is only a size
/// request; this view never resizes or shows/hides the host window.
pub fn content_height(snapshot: &PickerSnapshot) -> f32 {
    match &snapshot.stage {
        PickerStage::Choose { devices } => {
            let rows = unique_devices(devices).len();
            let list = if rows == 0 {
                EMPTY_LIST_HEIGHT
            } else {
                rows as f32 * DEVICE_ROW_HEIGHT
            };
            STEP_ZERO_CHROME + list
        }
        PickerStage::Sending(_) => SENDING_HEIGHT,
        PickerStage::Result(outcome) => match outcome {
            PickerOutcome::VerifiedSuccess { .. } => RESULT_BASE_HEIGHT,
            PickerOutcome::Failed { .. } | PickerOutcome::Cancelled { .. } => RESULT_DETAIL_HEIGHT,
        },
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct PickerProbes {
    pub rows: Vec<(SessionKey, Rect)>,
    pub direct: Vec<(SessionKey, Rect)>,
    pub send: Option<Rect>,
    pub cancel: Option<Rect>,
    pub retry: Option<Rect>,
    pub cancel_send: Option<Rect>,
    pub close: Option<Rect>,
    pub bar: Option<Rect>,
    pub checkboxes: Vec<(SessionKey, Rect)>,
    pub avatars: Vec<(SessionKey, Rect)>,
}

/// Stateful CPUI view for one picker window. Only local selection state lives
/// here; all business state is rebuildable from PickerSnapshot each frame.
#[derive(Debug, Default)]
pub struct PickerView {
    round: Option<u64>,
    selected: Vec<SessionKey>,
    #[cfg(test)]
    pub(crate) probes: PickerProbes,
}

impl PickerView {
    pub fn new() -> Self {
        Self::default()
    }

    /// Round currently tracked by local selection, if any frame was shown.
    pub fn tracked_round(&self) -> Option<u64> {
        self.round
    }

    /// Selected valid keys in selection order. Send intents always use snapshot
    /// display order instead; use those keys for any host-side projection.
    pub fn selected_keys(&self) -> &[SessionKey] {
        &self.selected
    }

    pub fn is_selected(&self, key: &SessionKey) -> bool {
        self.selected.contains(key)
    }

    /// Draws the host-supplied screen and returns at most one user intent from
    /// this frame. Never assumes window ownership or transitions the stage.
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &PickerSnapshot,
        theme: &PickerTheme,
    ) -> Option<PickerIntent> {
        self.sync(snapshot);
        #[cfg(test)]
        {
            self.probes = PickerProbes::default();
        }
        let th = *theme;
        match &snapshot.stage {
            PickerStage::Choose { devices } => {
                self.show_choose(ui, snapshot.round, snapshot.summary.as_str(), devices, th)
            }
            PickerStage::Sending(progress) => {
                self.show_sending(ui, snapshot.round, snapshot.summary.as_str(), progress, th)
            }
            PickerStage::Result(outcome) => {
                self.show_result(ui, snapshot.round, snapshot.summary.as_str(), outcome, th)
            }
        }
    }

    /// Selection follows (round, exact full key). A new round always starts
    /// empty; absent or blank keys are pruned before painting or reading input.
    fn sync(&mut self, snapshot: &PickerSnapshot) {
        if self.round != Some(snapshot.round) {
            self.round = Some(snapshot.round);
            self.selected.clear();
        }
        // Defensive: selection can never hold the same key twice or be blank.
        let mut seen = HashSet::new();
        self.selected
            .retain(|key| key.is_valid() && seen.insert(key.clone()));
        if let PickerStage::Choose { devices } = &snapshot.stage {
            let present: HashSet<&str> = unique_devices(devices)
                .into_iter()
                .map(|device| device.key.as_str())
                .collect();
            self.selected.retain(|key| present.contains(key.as_str()));
        }
    }

    fn show_choose(
        &mut self,
        ui: &mut Ui<'_>,
        round: u64,
        summary: &str,
        devices: &[PickerDevice],
        th: PickerTheme,
    ) -> Option<PickerIntent> {
        let rows = unique_devices(devices);
        let selected = &self.selected;
        let chosen_count = selected.len();
        #[cfg(test)]
        let probes = &mut self.probes;
        let mut toggled: Option<SessionKey> = None;
        let mut direct_target: Option<SessionKey> = None;
        let mut send_clicked = false;
        let mut cancel_clicked = false;
        let mut retry_clicked = false;

        // Round + stage are part of the CPUI key scope: changing either while a
        // button is held gives the new screen new widget identities, so the
        // stale release cannot become an intent for the new round/screen.
        ui.key((round, STAGE_CHOOSE, 0u8), |ui| {
            ui.container(Style::column().w_fill().h_fill().px(16.0).bg(th.surface))
                .children(|ui| {
                    spacer(ui, TOP_SPACE);
                    heading(
                        ui,
                        "发送到手机",
                        th.text,
                        summary,
                        HeaderGlyph::Phone(th.text_deep),
                        &th,
                    );
                    spacer(ui, AFTER_HEADER);
                    divider(ui, &th);
                    spacer(ui, AFTER_DIVIDER);

                    if rows.is_empty() {
                        // PushWindow empty block: 44px hint over the 56x32 retry button.
                        ui.container(Style::column().w_fill().h(EMPTY_LIST_HEIGHT))
                            .children(|ui| {
                                ui.container(Style::row().w_fill().h(EMPTY_HINT_HEIGHT))
                                    .children(|ui| {
                                        ui.text(EMPTY_HINT)
                                            .text_size(12.0)
                                            .text_color(th.text_2)
                                            .line_height(EMPTY_HINT_HEIGHT)
                                            .w_fill();
                                    });
                                let retry = text_button(
                                    ui,
                                    EMPTY_RETRY_WIDTH,
                                    FOOTER_HEIGHT,
                                    "重试",
                                    th,
                                    false,
                                );
                                if retry.clicked() {
                                    retry_clicked = true;
                                }
                                #[cfg(test)]
                                {
                                    probes.retry = Some(retry.rect());
                                }
                            });
                    } else {
                        for device in rows.iter().copied() {
                            let checked = selected.iter().any(|key| key == &device.key);
                            ui.key(device.key.as_str(), |ui| {
                                let (
                                    (
                                        checkbox_clicked,
                                        avatar_clicked,
                                        button_clicked,
                                        strip_clicked,
                                    ),
                                    row,
                                ) = ui
                                    .container(
                                        Style::row()
                                            .w_fill()
                                            .h(DEVICE_ROW_HEIGHT)
                                            .gap(12.0)
                                            .items_center(),
                                    )
                                    .hover(move |style| style.bg(th.hover_surface))
                                    .children_with_response(|ui| {
                                        // 18x18 checkbox, 1px border, radius 3; 12x12 check at (3,3).
                                        let (_, checkbox) = ui
                                            .container(
                                                Style::row()
                                                    .size(18.0, 18.0)
                                                    .rounded(3.0)
                                                    .border(
                                                        1.0,
                                                        if checked {
                                                            th.accent
                                                        } else {
                                                            th.border_strong
                                                        },
                                                    )
                                                    .bg(if checked {
                                                        th.accent
                                                    } else {
                                                        th.surface
                                                    }),
                                            )
                                            .children_with_response(|ui| {
                                                if checked {
                                                    ui.container(
                                                        Style::row()
                                                            .absolute()
                                                            .left(3.0)
                                                            .top(3.0)
                                                            .size(12.0, 12.0),
                                                    )
                                                    .children(|ui| {
                                                        check_glyph(ui, 12.0, th.on_accent)
                                                    });
                                                }
                                            });
                                        #[cfg(test)]
                                        {
                                            probes
                                                .checkboxes
                                                .push((device.key.clone(), checkbox.rect()));
                                        }

                                        // 32x32 circular avatar, first character uppercased.
                                        let (_, avatar) = ui
                                            .container(
                                                Style::row()
                                                    .size(32.0, 32.0)
                                                    .rounded(16.0)
                                                    .bg(th.sunken),
                                            )
                                            .children_with_response(|ui| {
                                                ui.text(device_avatar(device.name.as_str()))
                                                    .text_size(14.0)
                                                    .font_semibold()
                                                    .text_color(th.text_2)
                                                    .line_height(32.0)
                                                    .w_fill()
                                                    .text_align(Align::Center);
                                            });
                                        #[cfg(test)]
                                        {
                                            probes
                                                .avatars
                                                .push((device.key.clone(), avatar.rect()));
                                        }

                                        // Flexible name/status column: 14px name over 12px status.
                                        ui.container(Style::column().w_fill().gap(0.0)).children(
                                            |ui| {
                                                ui.text(device.name.as_str())
                                                    .text_size(14.0)
                                                    .text_color(th.text)
                                                    .line_height(20.0)
                                                    .w_fill()
                                                    .truncate();
                                                ui.text(device.status.as_str())
                                                    .text_size(12.0)
                                                    .text_color(th.text_2)
                                                    .line_height(16.0)
                                                    .w_fill()
                                                    .truncate();
                                            },
                                        );

                                        // Right-hand 76px strip is the click target for the 76x30
                                        // Send button centred vertically in the 56px row.
                                        let (button_clicked, strip) = ui
                                            .container(Style::row().w(76.0).h_fill().items_center())
                                            .children_with_response(|ui| {
                                                let (_, button) = ui
                                                    .container(
                                                        Style::row()
                                                            .w_fill()
                                                            .h(30.0)
                                                            .rounded(4.0)
                                                            .bg(th.accent),
                                                    )
                                                    .hover(move |style| style.bg(th.accent_hover))
                                                    .children_with_response(|ui| {
                                                        ui.text("发送")
                                                            .text_size(12.0)
                                                            .text_color(th.on_accent)
                                                            .line_height(30.0)
                                                            .w_fill()
                                                            .text_align(Align::Center);
                                                    });
                                                button.clicked()
                                            });
                                        #[cfg(test)]
                                        {
                                            probes.direct.push((device.key.clone(), strip.rect()));
                                        }
                                        (
                                            checkbox.clicked(),
                                            avatar.clicked(),
                                            button_clicked,
                                            strip.clicked(),
                                        )
                                    });
                                #[cfg(test)]
                                {
                                    probes.rows.push((device.key.clone(), row.rect()));
                                }
                                if button_clicked || strip_clicked {
                                    direct_target = Some(device.key.clone());
                                } else if checkbox_clicked || avatar_clicked || row.clicked() {
                                    toggled = Some(device.key.clone());
                                }
                            });
                        }
                    }

                    spacer(ui, BEFORE_FOOTER);

                    // Footer: 148x32 send-all on the left, 60x32 text Cancel on the right.
                    ui.container(Style::row().w_fill().h(FOOTER_HEIGHT))
                        .children(|ui| {
                            let send_label = if chosen_count == 0 {
                                "选择要发送的手机".to_owned()
                            } else {
                                format!("发送到选中的 {chosen_count} 台")
                            };
                            let send_bg = if chosen_count > 0 {
                                th.accent
                            } else {
                                th.divider_soft
                            };
                            let (_, send) = ui
                                .container(
                                    Style::row()
                                        .absolute()
                                        .left(0.0)
                                        .top(0.0)
                                        .size(FOOTER_BUTTON_WIDTH, FOOTER_HEIGHT)
                                        .rounded(4.0)
                                        .bg(send_bg),
                                )
                                .hover(move |style| {
                                    if chosen_count > 0 {
                                        style.bg(th.accent_hover)
                                    } else {
                                        style
                                    }
                                })
                                .children_with_response(|ui| {
                                    ui.text(send_label.as_str())
                                        .text_size(12.0)
                                        .text_color(if chosen_count > 0 {
                                            th.on_accent
                                        } else {
                                            th.text_3
                                        })
                                        .line_height(FOOTER_HEIGHT)
                                        .w_fill()
                                        .text_align(Align::Center);
                                });
                            if send.clicked() && chosen_count > 0 {
                                send_clicked = true;
                            }
                            #[cfg(test)]
                            {
                                probes.send = Some(send.rect());
                            }

                            let cancel = text_button(
                                ui,
                                CANCEL_BUTTON_WIDTH,
                                FOOTER_HEIGHT,
                                "取消",
                                th,
                                true,
                            );
                            if cancel.clicked() {
                                cancel_clicked = true;
                            }
                            #[cfg(test)]
                            {
                                probes.cancel = Some(cancel.rect());
                            }
                        });

                    spacer(ui, BOTTOM_SPACE);
                });
        });

        // One pointer release produces at most one intent. A row Send gesture
        // never also toggles selection, even if the nested response reports both.
        if retry_clicked {
            return Some(PickerIntent::Retry { round });
        }
        if cancel_clicked {
            return Some(PickerIntent::Cancel { round });
        }
        if let Some(key) = direct_target {
            return Some(PickerIntent::SendOne { round, key });
        }
        if send_clicked && chosen_count > 0 {
            let keys = selected_keys_in_display_order(&rows, selected);
            if !keys.is_empty() {
                return Some(PickerIntent::SendSelected { round, keys });
            }
        }
        if let Some(key) = toggled {
            toggle_selection(&mut self.selected, &key);
            return Some(PickerIntent::Toggle { round, key });
        }
        None
    }

    fn show_sending(
        &mut self,
        ui: &mut Ui<'_>,
        round: u64,
        summary: &str,
        progress: &PickerProgress,
        th: PickerTheme,
    ) -> Option<PickerIntent> {
        let title = format!("正在发送到 {}", progress.target_name);
        let mut cancel_send_clicked = false;
        #[cfg(test)]
        let probes = &mut self.probes;

        ui.key((round, STAGE_SENDING, 0u8), |ui| {
            ui.container(Style::column().w_fill().h_fill().px(16.0).bg(th.surface))
                .children(|ui| {
                    spacer(ui, 16.0);
                    heading(
                        ui,
                        title.as_str(),
                        th.text,
                        summary,
                        HeaderGlyph::Phone(th.text_deep),
                        &th,
                    );
                    spacer(ui, AFTER_HEADER);
                    divider(ui, &th);
                    spacer(ui, 14.0);

                    // Current file name (host adds the multi-file ordinal if any).
                    ui.container(Style::row().w_fill().h(20.0).items_center())
                        .children(|ui| {
                            ui.text(progress.file_name.as_str())
                                .text_size(13.0)
                                .text_color(th.text)
                                .line_height(20.0)
                                .w_fill()
                                .truncate();
                        });

                    spacer(ui, 8.0);

                    // 15px square progress bar. Purely presentation: fill/flow text
                    // and flags are host supplied and never become an outcome.
                    let bar = ui
                        .canvas(Sizing::FILL, BAR_HEIGHT)
                        .pointer_events_none()
                        .aria_label("发送进度")
                        .paint(move |p| paint_progress(p, progress, &th));
                    #[cfg(test)]
                    {
                        probes.bar = Some(bar.rect());
                    }
                    #[cfg(not(test))]
                    let _ = bar;

                    spacer(ui, 10.0);

                    // 15px semibold percent at x=0; 12px progress text at x=52.
                    ui.container(Style::row().w_fill().h(20.0).items_center())
                        .children(|ui| {
                            ui.text(progress.percent_text.as_str())
                                .text_size(15.0)
                                .font_semibold()
                                .text_color(th.text)
                                .line_height(20.0)
                                .w(52.0);
                            ui.text(progress.progress_text.as_str())
                                .text_size(12.0)
                                .text_color(th.text_2)
                                .line_height(20.0)
                                .w_fill()
                                .truncate();
                        });

                    spacer(ui, 14.0);

                    // Only one action on the sending screen: 76x32 CancelSend.
                    ui.container(Style::row().w_fill().h(FOOTER_HEIGHT))
                        .children(|ui| {
                            let cancel_send = text_button(
                                ui,
                                CANCEL_SEND_WIDTH,
                                FOOTER_HEIGHT,
                                "取消发送",
                                th,
                                true,
                            );
                            if cancel_send.clicked() {
                                cancel_send_clicked = true;
                            }
                            #[cfg(test)]
                            {
                                probes.cancel_send = Some(cancel_send.rect());
                            }
                        });

                    spacer(ui, BOTTOM_SPACE);
                });
        });

        if cancel_send_clicked {
            Some(PickerIntent::CancelSend { round })
        } else {
            None
        }
    }

    fn show_result(
        &mut self,
        ui: &mut Ui<'_>,
        round: u64,
        summary: &str,
        outcome: &PickerOutcome,
        th: PickerTheme,
    ) -> Option<PickerIntent> {
        let presentation = result_presentation(outcome, &th);
        let outcome_tag = match outcome {
            PickerOutcome::VerifiedSuccess { .. } => OUTCOME_SUCCESS,
            PickerOutcome::Failed { .. } => OUTCOME_FAILED,
            PickerOutcome::Cancelled { .. } => OUTCOME_CANCELLED,
        };
        let mut close_clicked = false;
        #[cfg(test)]
        let probes = &mut self.probes;

        ui.key((round, STAGE_RESULT, outcome_tag), |ui| {
            ui.container(Style::column().w_fill().h_fill().px(16.0).bg(th.surface))
                .children(|ui| {
                    spacer(ui, 16.0);
                    heading(
                        ui,
                        presentation.title.as_str(),
                        presentation.title_color,
                        summary,
                        presentation.glyph,
                        &th,
                    );
                    spacer(ui, AFTER_HEADER);
                    divider(ui, &th);
                    spacer(ui, 14.0);

                    // Failed and Cancelled both keep a 20px line, 8px gap and 32px
                    // Close row visible. VerifiedSuccess has no extra row/control.
                    if let Some((detail, color)) = presentation.detail.as_ref() {
                        ui.container(Style::row().w_fill().h(20.0).items_center())
                            .children(|ui| {
                                ui.text(detail.as_str())
                                    .text_size(12.0)
                                    .text_color(*color)
                                    .line_height(20.0)
                                    .w_fill()
                                    .truncate();
                            });
                        spacer(ui, 8.0);
                        ui.container(Style::row().w_fill().h(FOOTER_HEIGHT))
                            .children(|ui| {
                                let close = text_button(
                                    ui,
                                    CANCEL_BUTTON_WIDTH,
                                    FOOTER_HEIGHT,
                                    "关闭",
                                    th,
                                    true,
                                );
                                if close.clicked() {
                                    close_clicked = true;
                                }
                                #[cfg(test)]
                                {
                                    probes.close = Some(close.rect());
                                }
                            });
                    }

                    spacer(ui, BOTTOM_SPACE);
                });
        });

        if close_clicked {
            Some(PickerIntent::Close { round })
        } else {
            None
        }
    }
}

/// First occurrence of each valid full key, in snapshot display order.
fn unique_devices(devices: &[PickerDevice]) -> Vec<&PickerDevice> {
    let mut seen = HashSet::new();
    devices
        .iter()
        .filter(|device| device.key.is_valid() && seen.insert(device.key.as_str()))
        .collect()
}

/// Toggle by exact key. Returns whether the key is selected afterwards.
fn toggle_selection(selected: &mut Vec<SessionKey>, key: &SessionKey) -> bool {
    if !key.is_valid() {
        return false;
    }
    if let Some(index) = selected.iter().position(|candidate| candidate == key) {
        selected.remove(index);
        false
    } else {
        selected.push(key.clone());
        true
    }
}

/// Selected keys that are present in rows, unique, in display order.
fn selected_keys_in_display_order(
    rows: &[&PickerDevice],
    selected: &[SessionKey],
) -> Vec<SessionKey> {
    rows.iter()
        .filter(|device| selected.contains(&device.key))
        .map(|device| device.key.clone())
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum HeaderGlyph {
    Phone(Color),
    Check(Color),
}

struct ResultPresentation {
    title: String,
    title_color: Color,
    glyph: HeaderGlyph,
    detail: Option<(String, Color)>,
    #[cfg(test)]
    close: bool,
}

/// Maps only explicit host outcomes to visible copy/colors. Kept separate so
/// tests can prove failed, cancelled and verified success stay distinct.
fn result_presentation(outcome: &PickerOutcome, th: &PickerTheme) -> ResultPresentation {
    match outcome {
        PickerOutcome::VerifiedSuccess { target_name } => ResultPresentation {
            title: format!("已发送到 {target_name}"),
            title_color: th.text,
            glyph: HeaderGlyph::Check(th.success),
            detail: None,
            #[cfg(test)]
            close: false,
        },
        PickerOutcome::Failed { reason } => ResultPresentation {
            title: "发送失败".to_owned(),
            title_color: th.danger,
            glyph: HeaderGlyph::Phone(th.danger),
            detail: Some((reason.clone(), th.danger)),
            #[cfg(test)]
            close: true,
        },
        PickerOutcome::Cancelled { detail } => ResultPresentation {
            title: "已取消发送".to_owned(),
            title_color: th.text_2,
            glyph: HeaderGlyph::Phone(th.text_3),
            detail: Some((detail.clone(), th.text_2)),
            #[cfg(test)]
            close: true,
        },
    }
}

/// A fixed-height transparent row, as Slint's spacer Rectangles in the column.
fn spacer(ui: &mut Ui<'_>, height: f32) {
    ui.container(Style::row().w_fill().h(height))
        .children(|_| {});
}

fn divider(ui: &mut Ui<'_>, th: &PickerTheme) {
    ui.container(Style::row().w_fill().h(DIVIDER_HEIGHT).bg(th.border))
        .children(|_| {});
}

/// PushTextButton: transparent 4px-rounded text button, 13px text, hover-2.
/// align_right = true positions it at the parent's right edge on the 32px row.
fn text_button(
    ui: &mut Ui<'_>,
    width: f32,
    height: f32,
    label: &str,
    th: PickerTheme,
    align_right: bool,
) -> cpui::Response {
    let style = Style::row().size(width, height).rounded(4.0);
    let style = if align_right {
        style.absolute().right(0.0).top(0.0)
    } else {
        style
    };
    let (_, response) = ui
        .container(style)
        .hover(move |style| style.bg(th.hover_2))
        .children_with_response(|ui| {
            ui.text(label)
                .text_size(13.0)
                .text_color(th.text)
                .line_height(height)
                .w_fill()
                .text_align(Align::Center);
        });
    response
}

/// PushWindow's 40px title block: glyph at x=0, 15px semibold title in a
/// 22px box at x=32, 12px grey summary in an 18px box at x=32 y=20.
fn heading(
    ui: &mut Ui<'_>,
    title: &str,
    title_color: Color,
    summary: &str,
    glyph: HeaderGlyph,
    th: &PickerTheme,
) {
    ui.container(Style::row().w_fill().h(HEADER_HEIGHT))
        .children(|ui| {
            match glyph {
                HeaderGlyph::Phone(tint) => {
                    ui.container(Style::row().absolute().left(0.0).top(7.0).size(20.0, 26.0))
                        .children(|ui| phone_glyph(ui, tint));
                }
                HeaderGlyph::Check(tint) => {
                    ui.container(Style::row().absolute().left(0.0).top(10.0).size(20.0, 20.0))
                        .children(|ui| check_glyph(ui, 20.0, tint));
                }
            }
            ui.container(
                Style::row()
                    .absolute()
                    .left(32.0)
                    .right(0.0)
                    .top(0.0)
                    .h(22.0),
            )
            .children(|ui| {
                ui.text(title)
                    .text_size(15.0)
                    .font_semibold()
                    .text_color(title_color)
                    .line_height(22.0)
                    .w_fill()
                    .truncate();
            });
            ui.container(
                Style::row()
                    .absolute()
                    .left(32.0)
                    .right(0.0)
                    .top(20.0)
                    .h(18.0),
            )
            .children(|ui| {
                ui.text(summary)
                    .text_size(12.0)
                    .text_color(th.text_2)
                    .line_height(18.0)
                    .w_fill()
                    .truncate();
            });
        });
}

/// PhoneGlyph outline in its 20x26 viewbox: rounded phone body plus handset tick.
fn phone_glyph(ui: &mut Ui<'_>, tint: Color) {
    ui.canvas(20.0, 26.0).pointer_events_none().paint(move |p| {
        let mut path = Path::new();
        path.move_to(5.0, 1.0);
        path.cubic_to(3.3, 1.0, 2.0, 2.3, 2.0, 4.0);
        path.line_to(2.0, 22.0);
        path.cubic_to(2.0, 23.7, 3.3, 25.0, 5.0, 25.0);
        path.line_to(15.0, 25.0);
        path.cubic_to(16.7, 25.0, 18.0, 23.7, 18.0, 22.0);
        path.line_to(18.0, 4.0);
        path.cubic_to(18.0, 2.3, 16.7, 1.0, 15.0, 1.0);
        path.close();
        path.move_to(8.0, 21.0);
        path.line_to(12.0, 21.0);
        p.stroke_path(&path, StrokeStyle::new(1.6).cap(LineCap::Round), tint);
    });
}

/// CheckGlyph in a 20x20 viewbox drawn into size x size. Used at 12px for the
/// selected checkbox check and at 20px for the verified-success header icon.
fn check_glyph(ui: &mut Ui<'_>, size: f32, tint: Color) {
    ui.canvas(size, size).pointer_events_none().paint(move |p| {
        let scale = size / 20.0;
        let mut path = Path::new();
        path.move_to(3.0 * scale, 10.0 * scale);
        path.line_to(8.0 * scale, 15.0 * scale);
        path.line_to(17.0 * scale, 5.0 * scale);
        p.stroke_path(
            &path,
            StrokeStyle::new(2.0 * scale)
                .cap(LineCap::Round)
                .join(LineJoin::Round),
            tint,
        );
    });
}

/// First character of the display name, uppercased; middle dot for empty names.
fn device_avatar(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "·".to_string())
}

fn unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// 15px-high square bar: 1px border_strong, track fill, success fill/sweep.
/// Determinate fill uses clamp(fill) over the bar's inner width; indeterminate
/// covers the whole inner width with success regardless of fill. The 100px
/// sweep is an opaque-renderer approximation of Slint's white alpha gradient.
fn paint_progress(p: &mut Painter<'_>, progress: &PickerProgress, th: &PickerTheme) {
    let (w, h) = p.size();
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    p.rect(Rect::new(0.0, 0.0, w, h), th.track);
    let inner_w = (w - 2.0).max(0.0);
    let inner_h = (h - 2.0).max(0.0);
    if inner_w > 0.0 && inner_h > 0.0 {
        let fill = unit(progress.fill);
        let flow = unit(progress.flow);
        if progress.indeterminate {
            p.rect(Rect::new(1.0, 1.0, inner_w, inner_h), th.success);
            paint_sweep(p, 1.0, inner_w, inner_w, inner_h, flow);
        } else {
            let fill_w = inner_w * fill;
            if fill_w > 0.0 {
                p.rect(Rect::new(1.0, 1.0, fill_w, inner_h), th.success);
                paint_sweep(p, 1.0, fill_w, inner_w, inner_h, flow);
            }
        }
    }
    if w >= 2.0 && h >= 2.0 {
        p.rect(Rect::new(0.0, 0.0, w, 1.0), th.border_strong);
        p.rect(Rect::new(0.0, h - 1.0, w, 1.0), th.border_strong);
        p.rect(Rect::new(0.0, 0.0, 1.0, h), th.border_strong);
        p.rect(Rect::new(w - 1.0, 0.0, 1.0, h), th.border_strong);
    }
}

/// Clipped white glow band: 100px wide, alpha ramps to 0x60 at 40-60%.
fn paint_sweep(
    p: &mut Painter<'_>,
    clip_x: f32,
    clip_w: f32,
    inner_w: f32,
    inner_h: f32,
    flow: f32,
) {
    const GLOW_WIDTH: f32 = 100.0;
    const GLOW_HALF: f32 = 50.0;
    const GLOW_MAX_ALPHA: f32 = 0x60 as f32 / 255.0;
    const BAND: f32 = 4.0;
    if clip_w <= 0.0 || inner_w <= 0.0 || inner_h <= 0.0 {
        return;
    }
    let glow_left = 1.0 + inner_w * flow - GLOW_HALF;
    let start = glow_left.max(clip_x);
    let end = (glow_left + GLOW_WIDTH).min(clip_x + clip_w);
    if end <= start {
        return;
    }
    let mut x = start;
    while x < end {
        let next = (x + BAND).min(end);
        let mid = (x + next) * 0.5;
        let t = ((mid - glow_left) / GLOW_WIDTH).clamp(0.0, 1.0);
        let strength = if t < 0.4 {
            t / 0.4
        } else if t <= 0.6 {
            1.0
        } else {
            (1.0 - t) / 0.4
        };
        let alpha = GLOW_MAX_ALPHA * strength;
        if alpha > 0.0 {
            p.rect(
                Rect::new(x, 1.0, next - x, inner_h),
                Color::hex(0xFFFFFF).alpha(alpha),
            );
        }
        x = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: &str = "adb:R5CT12345ABCDEFG/session-0001";
    const KEY_B: &str = "adb:R5CT12345ABCDEFG/session-0002";
    const KEY_C: &str = "adb:R5CT99999ZYXWVUT/session-0001";

    fn key(value: &str) -> SessionKey {
        SessionKey::new(value)
    }

    fn device(key_value: &str, name: &str, status: &str) -> PickerDevice {
        PickerDevice::new(key_value, name, status)
    }

    fn choose(round: u64, devices: Vec<PickerDevice>) -> PickerSnapshot {
        PickerSnapshot::choose(round, "2 个文件 · 8.0 MB", devices)
    }

    fn progress() -> PickerProgress {
        PickerProgress {
            target_name: "手机 A".to_owned(),
            file_name: "photo.jpg".to_owned(),
            percent_text: "42%".to_owned(),
            progress_text: "5.2 MB / 12.4 MB · 1.0 MB/s".to_owned(),
            fill: 0.42,
            flow: 0.3,
            indeterminate: false,
        }
    }

    // ---------------- pure model and presentation tests ----------------

    #[test]
    fn theme_defaults_follow_locked_hfx_tokens_and_host_can_choose_dark() {
        let light = PickerTheme::light();
        let dark = PickerTheme::dark();
        assert_eq!(light.surface, Color::hex(0xFBFBFB));
        assert_eq!(light.text, Color::hex(0x1A1A1A));
        assert_eq!(light.text_2, Color::hex(0x5F5F5F));
        assert_eq!(light.text_3, Color::hex(0x8A8A8A));
        assert_eq!(light.text_deep, Color::hex(0x1A1A1A));
        assert_eq!(light.on_accent, Color::hex(0xFFFFFF));
        assert_eq!(light.success, Color::hex(0x0F7B0F));
        assert_eq!(light.success_2, Color::hex(0x0E6E0E));
        assert_eq!(light.danger, Color::hex(0xC42B1C));
        assert_eq!(light.border, Color::hex(0xECECEC));
        assert_eq!(light.divider_soft, Color::hex(0xECECEC));
        assert_eq!(light.border_strong, Color::hex(0xE4E4E4));
        assert_eq!(light.hover_surface, Color::hex(0xEEEEEE));
        assert_eq!(light.hover_2, Color::hex(0xEEEEEE));
        assert_eq!(light.sunken, Color::hex(0xEEEEEE));
        assert_eq!(light.track, Color::hex(0xE4E4E4));

        assert_eq!(dark.surface, Color::hex(0x2B2B2B));
        assert_eq!(dark.text, Color::hex(0xFFFFFF));
        assert_eq!(dark.text_2, Color::hex(0xCFCFCF));
        assert_eq!(dark.text_3, Color::hex(0x9B9B9B));
        assert_eq!(dark.text_deep, Color::hex(0xFFFFFF));
        assert_eq!(dark.on_accent, Color::hex(0x000000));
        assert_eq!(dark.success, Color::hex(0x6CCB5F));
        assert_eq!(dark.success_2, Color::hex(0x5CB84F));
        assert_eq!(dark.danger, Color::hex(0xFF99A4));
        assert_eq!(dark.border, Color::hex(0x262626));
        assert_eq!(dark.divider_soft, Color::hex(0x262626));
        assert_eq!(dark.border_strong, Color::hex(0x3A3A3A));
        assert_eq!(dark.hover_surface, Color::hex(0x2E2E2E));
        assert_eq!(dark.hover_2, Color::hex(0x2E2E2E));
        assert_eq!(dark.sunken, Color::hex(0x1C1C1C));
        assert_eq!(dark.track, Color::hex(0x3A3A3A));

        assert_eq!(PickerTheme::for_dark(true), dark);
        assert_eq!(PickerTheme::for_dark(false), light);
        assert_eq!(PickerTheme::default(), light);
    }

    #[test]
    fn content_height_matches_push_window_terms_for_all_three_screens() {
        assert_eq!(PICKER_WINDOW_WIDTH, 420.0);
        assert_eq!(content_height(&choose(1, Vec::new())), 201.0);
        assert_eq!(
            content_height(&choose(1, vec![device(KEY_A, "A", "在线")])),
            181.0
        );
        assert_eq!(
            content_height(&choose(
                1,
                vec![device(KEY_A, "A", "在线"), device(KEY_B, "B", "在线")]
            )),
            237.0
        );
        assert_eq!(
            content_height(&choose(
                1,
                vec![
                    device(KEY_A, "A", "在线"),
                    device(KEY_B, "B", "在线"),
                    device(KEY_C, "C", "在线")
                ]
            )),
            293.0
        );
        let duplicate = choose(
            1,
            vec![device(KEY_A, "A", "在线"), device(KEY_A, "A again", "离线")],
        );
        assert_eq!(displayed_rows(&duplicate), 1);
        assert_eq!(content_height(&duplicate), 181.0);
        assert_eq!(
            displayed_rows(&choose(1, vec![device(KEY_A, "A", "在线")])),
            1
        );

        let sending = PickerSnapshot::sending(2, "2 个文件 · 12.4 MB", progress());
        assert_eq!(content_height(&sending), 214.0);
        assert_eq!(displayed_rows(&sending), 0);

        let success = PickerSnapshot::result(
            3,
            "2 个文件 · 12.4 MB",
            PickerOutcome::VerifiedSuccess {
                target_name: "手机 A".to_owned(),
            },
        );
        let failed = PickerSnapshot::result(
            3,
            "2 个文件 · 12.4 MB",
            PickerOutcome::Failed {
                reason: "只发出 5.0 MB / 12.4 MB".to_owned(),
            },
        );
        let cancelled = PickerSnapshot::result(
            3,
            "2 个文件 · 12.4 MB",
            PickerOutcome::Cancelled {
                detail: "已发出 5.0 MB / 12.4 MB".to_owned(),
            },
        );
        assert_eq!(content_height(&success), 95.0);
        assert_eq!(content_height(&failed), 155.0);
        assert_eq!(content_height(&cancelled), 155.0);
        assert_eq!(displayed_rows(&success), 0);
    }

    #[test]
    fn result_copy_and_colors_keep_failed_cancelled_and_verified_success_distinct() {
        let th = PickerTheme::light();
        let failed = result_presentation(
            &PickerOutcome::Failed {
                reason: "连不上 手机 A（还没开始发送）".to_owned(),
            },
            &th,
        );
        assert_eq!(failed.title, "发送失败");
        assert_eq!(failed.title_color, th.danger);
        assert_eq!(failed.glyph, HeaderGlyph::Phone(th.danger));
        assert_eq!(
            failed.detail,
            Some(("连不上 手机 A（还没开始发送）".to_owned(), th.danger))
        );
        assert!(failed.close);

        let cancelled = result_presentation(
            &PickerOutcome::Cancelled {
                detail: "已发出 5.0 MB / 12.4 MB".to_owned(),
            },
            &th,
        );
        assert_eq!(cancelled.title, "已取消发送");
        assert_eq!(cancelled.title_color, th.text_2);
        assert_eq!(cancelled.glyph, HeaderGlyph::Phone(th.text_3));
        assert_eq!(
            cancelled.detail,
            Some(("已发出 5.0 MB / 12.4 MB".to_owned(), th.text_2))
        );
        assert!(cancelled.close);
        assert_ne!(failed.title, cancelled.title);
        assert_ne!(failed.title_color, cancelled.title_color);

        // Cancellation with no sent-byte detail still keeps its grey line row,
        // Close button and 155px height.
        let empty_cancel = result_presentation(
            &PickerOutcome::Cancelled {
                detail: String::new(),
            },
            &th,
        );
        assert_eq!(empty_cancel.detail, Some((String::new(), th.text_2)));
        assert!(empty_cancel.close);

        let verified = result_presentation(
            &PickerOutcome::VerifiedSuccess {
                target_name: "手机 A".to_owned(),
            },
            &th,
        );
        assert_eq!(verified.title, "已发送到 手机 A");
        assert_eq!(verified.title_color, th.text);
        assert_eq!(verified.glyph, HeaderGlyph::Check(th.success));
        assert_eq!(verified.detail, None);
        assert!(
            !verified.close,
            "PushWindow success screen has no Close button"
        );

        let dark = PickerTheme::dark();
        let dark_failed = result_presentation(
            &PickerOutcome::Failed {
                reason: String::new(),
            },
            &dark,
        );
        assert_eq!(dark_failed.title_color, dark.danger);
    }

    #[test]
    fn toggle_is_keyed_by_full_session_key_and_send_order_is_display_order() {
        // Keys share a long prefix and differ only late; trailing space is a
        // distinct valid identity and is never trimmed.
        let spaced = format!("{KEY_A} ");
        let devices = vec![
            device(KEY_B, "手机 B", "在线"),
            device(KEY_A, "手机 A", "在线"),
            device(spaced.as_str(), "手机 A 副本", "在线"),
        ];
        let rows = unique_devices(&devices);
        assert_eq!(rows.len(), 3);

        let mut selected = Vec::new();
        assert!(toggle_selection(&mut selected, &key(KEY_A)));
        assert!(toggle_selection(&mut selected, &key(KEY_B)));
        // Insertion order was A, B; emitted order follows the snapshot (B, A).
        assert_eq!(selected, vec![key(KEY_A), key(KEY_B)]);
        assert_eq!(
            selected_keys_in_display_order(&rows, &selected),
            vec![key(KEY_B), key(KEY_A)]
        );
        // Selecting the full key with trailing space does not alias KEY_A.
        assert!(toggle_selection(&mut selected, &key(&spaced)));
        assert_eq!(
            selected_keys_in_display_order(&rows, &selected),
            vec![key(KEY_B), key(KEY_A), key(&spaced)]
        );
        // Toggling removes only that exact key.
        assert!(!toggle_selection(&mut selected, &key(KEY_A)));
        assert_eq!(
            selected_keys_in_display_order(&rows, &selected),
            vec![key(KEY_B), key(&spaced)]
        );
        // Blank identity never selects and unknown keys are never emitted.
        for blank in ["", " ", "\t"] {
            assert!(!toggle_selection(&mut selected, &key(blank)));
            assert!(!key(blank).is_valid());
        }
        assert_eq!(
            selected_keys_in_display_order(&rows, &selected),
            vec![key(KEY_B), key(&spaced)]
        );
        assert!(selected_keys_in_display_order(&rows, &[key("not-present")]).is_empty());
    }

    #[test]
    fn same_round_keeps_selection_across_status_name_and_order_changes() {
        let mut view = PickerView::new();
        let before = choose(
            7,
            vec![
                device(KEY_A, "手机 A", "在线"),
                device(KEY_B, "手机 B", "在线"),
            ],
        );
        view.sync(&before);
        assert_eq!(view.tracked_round(), Some(7));
        toggle_selection(&mut view.selected, &key(KEY_A));
        assert!(view.is_selected(&key(KEY_A)));

        let after = choose(
            7,
            vec![
                device(KEY_B, "手机 B", "在线"),
                device(KEY_A, "改名的手机", "重试中"),
            ],
        );
        view.sync(&after);
        assert_eq!(view.selected, vec![key(KEY_A)]);
        let rows = unique_devices(match &after.stage {
            PickerStage::Choose { devices } => devices,
            _ => unreachable!(),
        });
        assert_eq!(
            selected_keys_in_display_order(&rows, &view.selected),
            vec![key(KEY_A)]
        );
    }

    #[test]
    fn new_round_resets_selection_and_old_round_does_not_restore_it() {
        let mut view = PickerView::new();
        let round7 = choose(
            7,
            vec![
                device(KEY_A, "手机 A", "在线"),
                device(KEY_B, "手机 B", "在线"),
            ],
        );
        view.sync(&round7);
        toggle_selection(&mut view.selected, &key(KEY_A));
        toggle_selection(&mut view.selected, &key(KEY_B));

        // Same key comes back in round 8: nothing selected.
        let round8 = choose(8, vec![device(KEY_A, "手机 A", "在线")]);
        view.sync(&round8);
        assert!(view.selected.is_empty());
        assert_eq!(view.tracked_round(), Some(8));

        toggle_selection(&mut view.selected, &key(KEY_A));
        // Removing the selected key inside the same round prunes it; returning
        // it does not resurrect the old selection.
        let shrunk = choose(8, vec![device(KEY_B, "手机 B", "在线")]);
        view.sync(&shrunk);
        assert!(view.selected.is_empty());
        view.sync(&round8);
        assert!(view.selected.is_empty());

        // Even a later numeric return to round 7 is a change and starts empty.
        view.sync(&round7);
        assert!(view.selected.is_empty());
        assert_eq!(view.tracked_round(), Some(7));
    }

    #[test]
    fn duplicate_rows_removed_and_blank_keys_are_handled_reliably() {
        let devices = vec![
            device(KEY_A, "A first", "在线"),
            device(KEY_A, "A duplicate", "离线"),
            device(KEY_B, "B", "在线"),
            device(KEY_B, "B duplicate", "在线"),
            device("   ", "blank", "在线"),
        ];
        let duplicate = choose(3, devices);
        let PickerStage::Choose { devices } = &duplicate.stage else {
            unreachable!()
        };
        let rows = unique_devices(devices);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "A first", "first occurrence wins");
        assert_eq!(rows[1].key, key(KEY_B));

        let mut view = PickerView::new();
        view.sync(&duplicate);
        toggle_selection(&mut view.selected, &key(KEY_A));
        toggle_selection(&mut view.selected, &key(KEY_B));
        // Defensive duplicate selected entries are collapsed by sync.
        view.selected.push(key(KEY_A));
        view.sync(&duplicate);
        assert_eq!(view.selected, vec![key(KEY_A), key(KEY_B)]);
        let keys = selected_keys_in_display_order(&rows, &view.selected);
        assert_eq!(keys, vec![key(KEY_A), key(KEY_B)]);
        let unique: HashSet<&SessionKey> = keys.iter().collect();
        assert_eq!(
            unique.len(),
            keys.len(),
            "duplicate rows never duplicate a target"
        );

        // Only A and C remain: B is removed from selection.
        let remaining = choose(
            3,
            vec![device(KEY_A, "A first", "在线"), device(KEY_C, "C", "在线")],
        );
        view.sync(&remaining);
        assert_eq!(view.selected, vec![key(KEY_A)]);
        let PickerStage::Choose { devices } = &remaining.stage else {
            unreachable!()
        };
        assert_eq!(
            selected_keys_in_display_order(&unique_devices(devices), &view.selected),
            vec![key(KEY_A)]
        );

        // Blank-only lists are empty states, not selectable rows.
        let blanks = choose(
            4,
            vec![device("", "empty", "在线"), device(" \t", "tab", "在线")],
        );
        assert_eq!(displayed_rows(&blanks), 0);
        assert_eq!(content_height(&blanks), 201.0);
        let mut blank_view = PickerView::new();
        blank_view.sync(&blanks);
        toggle_selection(&mut blank_view.selected, &key(""));
        assert!(blank_view.selected.is_empty());
    }

    // ---------------- offscreen CPUI interaction tests ----------------

    struct Harness {
        view: PickerView,
        snapshot: PickerSnapshot,
        theme: PickerTheme,
        action: Option<PickerIntent>,
    }

    impl Harness {
        fn new(snapshot: PickerSnapshot) -> Self {
            Self {
                view: PickerView::new(),
                snapshot,
                theme: PickerTheme::light(),
                action: None,
            }
        }
    }

    impl cpui::App for Harness {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            if let Some(action) = self.view.show(ui, &self.snapshot, &self.theme) {
                self.action = Some(action);
            }
        }
    }

    fn offscreen(height: f32) -> (cpui::Context, cpui::Offscreen) {
        let target = cpui::Offscreen::new(PICKER_WINDOW_WIDTH, height, 1.0)
            .expect("CPUI offscreen renderer needs a usable system font");
        (cpui::Context::new(cpui::Theme::light()), target)
    }

    fn draw(ctx: &mut cpui::Context, target: &mut cpui::Offscreen, app: &mut Harness) {
        ctx.frame(target, app);
    }

    fn center(rect: Rect) -> (f32, f32) {
        (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0)
    }

    fn assert_rect(got: Rect, want: (f32, f32, f32, f32), what: &str) {
        let got = (got.x, got.y, got.w, got.h);
        for (i, (a, b)) in [got.0, got.1, got.2, got.3]
            .into_iter()
            .zip([want.0, want.1, want.2, want.3])
            .enumerate()
        {
            assert!(
                (a - b).abs() < 0.5,
                "{what}: got {got:?}, want {want:?} (component {i})"
            );
        }
    }

    fn assert_bounds(got: (f64, f64, f64, f64), want: (f64, f64, f64, f64), what: &str) {
        for (i, (a, b)) in [got.0, got.1, got.2, got.3]
            .into_iter()
            .zip([want.0, want.1, want.2, want.3])
            .enumerate()
        {
            assert!(
                (a - b).abs() < 0.5,
                "{what}: got {got:?}, want {want:?} (component {i})"
            );
        }
    }

    /// Bounds of the accessible text node holding text: CPUI text widgets
    /// report their allocated box in f64 physical/logical bounds.
    fn text_bounds(ctx: &cpui::Context, text: &str) -> (f64, f64, f64, f64) {
        let (_, node) = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, node)| node.label() == Some(text) || node.value() == Some(text))
            .unwrap_or_else(|| panic!("no accessible text {text}"));
        let bounds = node.bounds().expect("accessible text bounds");
        (bounds.x0, bounds.y0, bounds.x1, bounds.y1)
    }

    fn visible_text(ctx: &cpui::Context) -> Vec<String> {
        ctx.accessibility()
            .nodes
            .iter()
            .filter_map(|(_, node)| {
                node.label()
                    .map(str::to_owned)
                    .or_else(|| node.value().map(str::to_owned))
            })
            .collect()
    }

    fn has_text(ctx: &cpui::Context, wanted: &str) -> bool {
        visible_text(ctx).iter().any(|text| text == wanted)
    }

    /// Press and release at at. A press alone must never act; the returned
    /// intent is from the completed gesture frame.
    fn click_at(
        ctx: &mut cpui::Context,
        target: &mut cpui::Offscreen,
        app: &mut Harness,
        at: (f32, f32),
    ) -> Option<PickerIntent> {
        app.action = None;
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        draw(ctx, target, app);
        assert!(app.action.is_none(), "a press alone must not act");
        ctx.input.released = true;
        ctx.input.down = false;
        draw(ctx, target, app);
        ctx.input.released = false;
        ctx.input.pointer = None;
        draw(ctx, target, app);
        app.action.take()
    }

    fn press_at(
        ctx: &mut cpui::Context,
        target: &mut cpui::Offscreen,
        app: &mut Harness,
        at: (f32, f32),
    ) {
        app.action = None;
        ctx.input.pointer = Some(at);
        ctx.input.pressed = true;
        ctx.input.down = true;
        draw(ctx, target, app);
        assert!(app.action.is_none(), "a press alone must not act");
    }

    fn release_at(
        ctx: &mut cpui::Context,
        target: &mut cpui::Offscreen,
        app: &mut Harness,
    ) -> Option<PickerIntent> {
        ctx.input.released = true;
        ctx.input.down = false;
        draw(ctx, target, app);
        ctx.input.released = false;
        ctx.input.pointer = None;
        draw(ctx, target, app);
        app.action.take()
    }

    fn pixel_at(target: &cpui::Offscreen, x: usize, y: usize) -> u32 {
        let shot = target.snapshot();
        shot.pixels[y * shot.width as usize + x] & 0x00ff_ffff
    }

    #[test]
    fn offscreen_step_zero_follows_push_window_geometry_and_keeps_full_keys() {
        let snap = choose(
            21,
            vec![
                device(KEY_A, "Xiaomi Pad 7 Pro", "已连接 · 10 条通道"),
                device(KEY_B, "Pixel 9", "正在连接…"),
            ],
        );
        let height = content_height(&snap);
        assert_eq!(height, 237.0);
        let mut app = Harness::new(snap);
        let (mut ctx, mut target) = offscreen(height);
        let frame = ctx.frame(&mut target, &mut app);
        assert_eq!(
            frame.window_size, None,
            "the view must not resize the host window"
        );
        assert_eq!(
            app.action, None,
            "opening the picker must not select or send"
        );
        draw(&mut ctx, &mut target, &mut app);

        let shot = target.snapshot();
        assert_eq!((shot.width, shot.height), (420, 237));
        assert_eq!(
            pixel_at(&target, 0, 0),
            0xfbfbfb,
            "window background is HfxTheme.surface"
        );
        assert_eq!(
            pixel_at(&target, 419, 236),
            0xfbfbfb,
            "surface reaches bottom-right corner"
        );
        assert_eq!(
            pixel_at(&target, 20, 66),
            0xececec,
            "1px border divider after 40px header"
        );
        assert_eq!(
            pixel_at(&target, 20, 210),
            0xececec,
            "disabled send-all fill is divider-soft"
        );

        let p = &app.view.probes;
        assert_eq!(p.rows.len(), 2);
        assert_eq!(p.rows[0].0, key(KEY_A));
        assert_eq!(p.rows[1].0, key(KEY_B));
        assert_rect(
            p.rows[0].1,
            (16.0, 73.0, 388.0, 56.0),
            "first 56px device row",
        );
        assert_rect(
            p.rows[1].1,
            (16.0, 129.0, 388.0, 56.0),
            "second 56px device row",
        );
        assert_rect(
            p.checkboxes[0].1,
            (16.0, 92.0, 18.0, 18.0),
            "row 1 checkbox",
        );
        assert_rect(
            p.checkboxes[1].1,
            (16.0, 148.0, 18.0, 18.0),
            "row 2 checkbox",
        );
        assert_rect(p.avatars[0].1, (46.0, 85.0, 32.0, 32.0), "row 1 avatar");
        assert_rect(p.avatars[1].1, (46.0, 141.0, 32.0, 32.0), "row 2 avatar");
        assert_rect(
            p.direct[0].1,
            (328.0, 73.0, 76.0, 56.0),
            "row 1 send strip spans row height",
        );
        assert_rect(
            p.direct[1].1,
            (328.0, 129.0, 76.0, 56.0),
            "row 2 send strip spans row height",
        );
        assert_rect(
            p.send.expect("send-all"),
            (16.0, 193.0, 148.0, 32.0),
            "send-all 148x32",
        );
        assert_rect(
            p.cancel.expect("cancel"),
            (344.0, 193.0, 60.0, 32.0),
            "cancel 60x32",
        );
        assert!(p.retry.is_none(), "no retry button with devices");
        assert!(p.cancel_send.is_none() && p.close.is_none() && p.bar.is_none());

        assert_bounds(
            text_bounds(&ctx, "发送到手机"),
            (48.0, 14.0, 404.0, 36.0),
            "15px title box",
        );
        assert_bounds(
            text_bounds(&ctx, "2 个文件 · 8.0 MB"),
            (48.0, 34.0, 404.0, 52.0),
            "12px summary box overlaps title box by 2px as in PushWindow",
        );
        assert_bounds(
            text_bounds(&ctx, "Xiaomi Pad 7 Pro"),
            (90.0, 83.0, 316.0, 103.0),
            "row 1 name",
        );
        assert_bounds(
            text_bounds(&ctx, "已连接 · 10 条通道"),
            (90.0, 103.0, 316.0, 119.0),
            "row 1 status",
        );
        assert_bounds(
            text_bounds(&ctx, "Pixel 9"),
            (90.0, 139.0, 316.0, 159.0),
            "row 2 name",
        );
        assert_bounds(
            text_bounds(&ctx, "正在连接…"),
            (90.0, 159.0, 316.0, 175.0),
            "row 2 status",
        );
        assert_bounds(
            text_bounds(&ctx, "选择要发送的手机"),
            (16.0, 193.0, 164.0, 225.0),
            "send-all label fills disabled 148x32 button",
        );
        assert_bounds(
            text_bounds(&ctx, "取消"),
            (344.0, 193.0, 404.0, 225.0),
            "cancel label",
        );

        // Opening the screen selected nothing and emitted nothing. Disabled
        // send-all ignores real clicks; checking a row only toggles.
        let disabled_send = center(app.view.probes.send.expect("send-all"));
        assert_eq!(
            click_at(&mut ctx, &mut target, &mut app, disabled_send),
            None
        );
        assert!(app.view.selected.is_empty());

        let row_a = app
            .view
            .probes
            .rows
            .iter()
            .find(|(session, _)| session == &key(KEY_A))
            .expect("row A")
            .1;
        let toggled = click_at(&mut ctx, &mut target, &mut app, center(row_a));
        assert_eq!(
            toggled,
            Some(PickerIntent::Toggle {
                round: 21,
                key: key(KEY_A)
            }),
            "checking a row alone only toggles selection, never sends"
        );
        assert_eq!(app.view.selected, vec![key(KEY_A)]);
        assert!(has_text(&ctx, "发送到选中的 1 台"));
        assert_eq!(
            pixel_at(&target, 20, 210),
            0x005fb8,
            "enabled send-all uses main accent blue"
        );

        let send = center(app.view.probes.send.expect("send-all"));
        let before = app.snapshot.clone();
        let sent = click_at(&mut ctx, &mut target, &mut app, send);
        assert_eq!(
            sent,
            Some(PickerIntent::SendSelected {
                round: 21,
                keys: vec![key(KEY_A)]
            })
        );
        assert_eq!(app.snapshot, before, "the view returned an intent only");
        assert_eq!(
            app.view.selected,
            vec![key(KEY_A)],
            "view does not clear on intent"
        );
    }

    #[test]
    fn offscreen_toggle_and_send_keep_the_same_full_key_across_status_update() {
        let snap = choose(
            11,
            vec![
                device(KEY_A, "手机 A", "在线"),
                device(KEY_B, "手机 B", "在线"),
            ],
        );
        let mut app = Harness::new(snap);
        let (mut ctx, mut target) = offscreen(237.0);
        draw(&mut ctx, &mut target, &mut app);
        let row_a = app
            .view
            .probes
            .rows
            .iter()
            .find(|(session, _)| session == &key(KEY_A))
            .expect("row A")
            .1;
        press_at(&mut ctx, &mut target, &mut app, center(row_a));
        if let PickerStage::Choose { devices } = &mut app.snapshot.stage {
            devices[0].status = "重试中".to_owned();
            devices[0].name = "改名的手机".to_owned();
        }
        draw(&mut ctx, &mut target, &mut app);
        assert!(
            app.action.is_none(),
            "holding while row text changes must not act"
        );
        let toggled = release_at(&mut ctx, &mut target, &mut app);
        assert_eq!(
            toggled,
            Some(PickerIntent::Toggle {
                round: 11,
                key: key(KEY_A)
            }),
            "selection follows the full key, not row index or old label"
        );
        assert_eq!(app.view.selected, vec![key(KEY_A)]);
        draw(&mut ctx, &mut target, &mut app);
        assert!(has_text(&ctx, "改名的手机"));
        assert!(has_text(&ctx, "发送到选中的 1 台"));

        let send = center(app.view.probes.send.expect("send-all"));
        press_at(&mut ctx, &mut target, &mut app, send);
        if let PickerStage::Choose { devices } = &mut app.snapshot.stage {
            devices[0].status = "已连接 · 10 条通道".to_owned();
        }
        draw(&mut ctx, &mut target, &mut app);
        assert!(
            app.action.is_none(),
            "holding send-all while status changes must not act"
        );
        let sent = release_at(&mut ctx, &mut target, &mut app);
        assert_eq!(
            sent,
            Some(PickerIntent::SendSelected {
                round: 11,
                keys: vec![key(KEY_A)]
            })
        );
    }

    #[test]
    fn offscreen_multi_send_is_in_display_order_and_row_send_does_not_toggle() {
        let snap = choose(
            12,
            vec![
                device(KEY_B, "手机 B", "在线"),
                device(KEY_A, "手机 A", "在线"),
            ],
        );
        let mut app = Harness::new(snap);
        let (mut ctx, mut target) = offscreen(237.0);
        draw(&mut ctx, &mut target, &mut app);
        let row_a = app
            .view
            .probes
            .rows
            .iter()
            .find(|(session, _)| session == &key(KEY_A))
            .expect("row A")
            .1;
        let row_b = app
            .view
            .probes
            .rows
            .iter()
            .find(|(session, _)| session == &key(KEY_B))
            .expect("row B")
            .1;
        // Select in reverse display order: A then B.
        assert_eq!(
            click_at(&mut ctx, &mut target, &mut app, center(row_a)),
            Some(PickerIntent::Toggle {
                round: 12,
                key: key(KEY_A)
            })
        );
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(
            click_at(&mut ctx, &mut target, &mut app, center(row_b)),
            Some(PickerIntent::Toggle {
                round: 12,
                key: key(KEY_B)
            })
        );
        assert_eq!(app.view.selected, vec![key(KEY_A), key(KEY_B)]);
        assert!(has_text(&ctx, "发送到选中的 2 台"));
        let before = app.snapshot.clone();
        let send_at = center(app.view.probes.send.expect("send-all"));
        let sent = click_at(&mut ctx, &mut target, &mut app, send_at);
        assert_eq!(
            sent,
            Some(PickerIntent::SendSelected {
                round: 12,
                keys: vec![key(KEY_B), key(KEY_A)],
            }),
            "selected targets follow snapshot display order, not click order"
        );
        assert_eq!(app.snapshot, before);

        // Per-row Send targets only that full key and leaves multi-selection alone.
        let mut direct = Harness::new(choose(
            14,
            vec![
                device(KEY_A, "手机 A", "在线"),
                device(KEY_B, "手机 B", "在线"),
            ],
        ));
        let (mut dctx, mut dtarget) = offscreen(237.0);
        draw(&mut dctx, &mut dtarget, &mut direct);
        let direct_b = direct
            .view
            .probes
            .direct
            .iter()
            .find(|(session, _)| session == &key(KEY_B))
            .expect("direct send B")
            .1;
        press_at(&mut dctx, &mut dtarget, &mut direct, center(direct_b));
        if let PickerStage::Choose { devices } = &mut direct.snapshot.stage {
            devices[1].status = "重试中".to_owned();
        }
        draw(&mut dctx, &mut dtarget, &mut direct);
        assert!(direct.action.is_none());
        let one = release_at(&mut dctx, &mut dtarget, &mut direct);
        assert_eq!(
            one,
            Some(PickerIntent::SendOne {
                round: 14,
                key: key(KEY_B)
            })
        );
        assert!(
            direct.view.selected.is_empty(),
            "per-row Send is an explicit one-target intent and never toggles selection"
        );
    }

    #[test]
    fn offscreen_empty_state_retry_and_cancel_never_send_or_cancel_transfers() {
        let mut app = Harness::new(choose(13, Vec::new()));
        let height = content_height(&app.snapshot);
        assert_eq!(height, 201.0);
        let (mut ctx, mut target) = offscreen(height);
        let frame = ctx.frame(&mut target, &mut app);
        assert_eq!(frame.window_size, None);
        draw(&mut ctx, &mut target, &mut app);
        assert!(app.view.probes.rows.is_empty());
        assert!(app.view.probes.checkboxes.is_empty() && app.view.probes.avatars.is_empty());
        assert!(app.view.probes.direct.is_empty());
        assert_rect(
            app.view.probes.retry.expect("retry"),
            (16.0, 117.0, 56.0, 32.0),
            "retry 56x32",
        );
        assert_rect(
            app.view.probes.send.expect("send-all"),
            (16.0, 157.0, 148.0, 32.0),
            "send-all 148x32",
        );
        assert_rect(
            app.view.probes.cancel.expect("cancel"),
            (344.0, 157.0, 60.0, 32.0),
            "cancel 60x32",
        );
        assert_eq!(pixel_at(&target, 0, 0), 0xfbfbfb);
        assert_eq!(
            pixel_at(&target, 20, 175),
            0xececec,
            "empty-state send-all stays disabled"
        );

        assert_bounds(
            text_bounds(&ctx, EMPTY_HINT),
            (16.0, 73.0, 404.0, 117.0),
            "44px hint over retry in the 76px empty block",
        );
        assert_bounds(
            text_bounds(&ctx, "重试"),
            (16.0, 117.0, 72.0, 149.0),
            "retry label",
        );
        assert_bounds(
            text_bounds(&ctx, "选择要发送的手机"),
            (16.0, 157.0, 164.0, 189.0),
            "disabled send-all label",
        );
        assert_bounds(
            text_bounds(&ctx, "取消"),
            (344.0, 157.0, 404.0, 189.0),
            "cancel label",
        );

        // Retry only asks for a refresh; it is neither send nor any cancellation.
        let retry = center(app.view.probes.retry.expect("retry"));
        let retried = click_at(&mut ctx, &mut target, &mut app, retry);
        assert_eq!(retried, Some(PickerIntent::Retry { round: 13 }));
        assert!(!matches!(
            retried,
            Some(
                PickerIntent::Cancel { .. }
                    | PickerIntent::CancelSend { .. }
                    | PickerIntent::Close { .. }
            )
        ));
        assert!(app.view.selected.is_empty());
        assert_eq!(
            app.action, None,
            "the intent was consumed without another frame acting"
        );
        assert!(has_text(&ctx, EMPTY_HINT));

        // Host refreshes devices in the same round; rows appear, nothing auto-selected.
        // CPUI responses report the previous frame's settled geometry, so let
        // the new layout settle for one frame before reading probe rectangles.
        app.snapshot = choose(13, vec![device(KEY_A, "手机 A", "在线")]);
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(app.view.probes.rows.len(), 1);
        assert_eq!(app.view.probes.rows[0].0, key(KEY_A));
        assert!(app.view.selected.is_empty());
        assert_eq!(
            app.action, None,
            "arriving devices never auto-select or auto-send"
        );

        let cancel_at = center(app.view.probes.cancel.expect("cancel"));
        let cancelled = click_at(&mut ctx, &mut target, &mut app, cancel_at);
        assert_eq!(cancelled, Some(PickerIntent::Cancel { round: 13 }));
        assert!(app.view.selected.is_empty());
        assert_eq!(
            app.snapshot.stage,
            PickerStage::Choose {
                devices: vec![device(KEY_A, "手机 A", "在线")]
            },
            "Cancel is only a dismiss intent; the view mutates no host state"
        );
    }

    #[test]
    fn offscreen_duplicate_rows_render_once_and_removed_selection_is_pruned() {
        let mut app = Harness::new(choose(
            15,
            vec![
                device(KEY_A, "A first", "在线"),
                device(KEY_A, "A duplicate", "离线"),
                device(KEY_B, "手机 B", "在线"),
            ],
        ));
        let height = content_height(&app.snapshot);
        assert_eq!(height, 237.0);
        let (mut ctx, mut target) = offscreen(height);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(
            app.view.probes.rows.len(),
            2,
            "duplicates are not keyed twice"
        );
        assert_eq!(app.view.probes.rows[0].0, key(KEY_A));
        assert_eq!(app.view.probes.rows[1].0, key(KEY_B));
        assert!(has_text(&ctx, "A first"));
        assert!(!has_text(&ctx, "A duplicate"));

        let row_a = center(app.view.probes.rows[0].1);
        assert_eq!(
            click_at(&mut ctx, &mut target, &mut app, row_a),
            Some(PickerIntent::Toggle {
                round: 15,
                key: key(KEY_A)
            })
        );
        assert_eq!(app.view.selected, vec![key(KEY_A)]);
        draw(&mut ctx, &mut target, &mut app);
        assert!(has_text(&ctx, "发送到选中的 1 台"));

        // Host's next frame removes the selected key. The view prunes it even
        // before any click, so stale A cannot be included in a send.
        app.snapshot = choose(15, vec![device(KEY_B, "手机 B", "在线")]);
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert!(app.view.selected.is_empty());
        assert!(has_text(&ctx, "选择要发送的手机"));
        assert_eq!(app.view.probes.rows.len(), 1);
        assert_eq!(app.view.probes.rows[0].0, key(KEY_B));
        let disabled_send = center(app.view.probes.send.expect("send-all"));
        assert_eq!(
            click_at(&mut ctx, &mut target, &mut app, disabled_send),
            None
        );

        // Reappearing in the same round does not resurrect the pruned selection.
        app.snapshot = choose(
            15,
            vec![
                device(KEY_A, "A first", "在线"),
                device(KEY_B, "手机 B", "在线"),
            ],
        );
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert!(app.view.selected.is_empty());
        let send = center(app.view.probes.send.expect("send-all"));
        assert_eq!(click_at(&mut ctx, &mut target, &mut app, send), None);
        let row_b = app
            .view
            .probes
            .rows
            .iter()
            .find(|(session, _)| session == &key(KEY_B))
            .expect("row B")
            .1;
        assert_eq!(
            click_at(&mut ctx, &mut target, &mut app, center(row_b)),
            Some(PickerIntent::Toggle {
                round: 15,
                key: key(KEY_B)
            })
        );
        assert_eq!(app.view.selected, vec![key(KEY_B)]);
    }

    #[test]
    fn offscreen_round_change_during_press_never_toggles_the_new_round() {
        let mut app = Harness::new(choose(
            61,
            vec![
                device(KEY_A, "手机 A", "在线"),
                device(KEY_B, "手机 B", "在线"),
            ],
        ));
        let (mut ctx, mut target) = offscreen(237.0);
        draw(&mut ctx, &mut target, &mut app);
        let row_a = app
            .view
            .probes
            .rows
            .iter()
            .find(|(session, _)| session == &key(KEY_A))
            .expect("row A")
            .1;
        press_at(&mut ctx, &mut target, &mut app, center(row_a));

        // A new batch arrives while the pointer is still down at the same spot.
        app.snapshot = choose(
            62,
            vec![
                device(KEY_A, "手机 A", "在线"),
                device(KEY_B, "手机 B", "在线"),
            ],
        );
        app.action = None;
        draw(&mut ctx, &mut target, &mut app);
        assert!(
            app.action.is_none(),
            "the new round must not act on the old press"
        );
        let released = release_at(&mut ctx, &mut target, &mut app);
        assert_eq!(released, None, "stale release cannot toggle round 62");
        assert_eq!(app.view.tracked_round(), Some(62));
        assert!(app.view.selected.is_empty());

        // An ordinary new gesture on round 62 is keyed and round-bearing.
        draw(&mut ctx, &mut target, &mut app);
        let row_a = app
            .view
            .probes
            .rows
            .iter()
            .find(|(session, _)| session == &key(KEY_A))
            .expect("row A in round 62")
            .1;
        assert_eq!(
            click_at(&mut ctx, &mut target, &mut app, center(row_a)),
            Some(PickerIntent::Toggle {
                round: 62,
                key: key(KEY_A)
            })
        );
        assert_eq!(app.view.selected, vec![key(KEY_A)]);
    }

    #[test]
    fn offscreen_sending_only_emits_cancel_send_and_never_infers_outcome_from_progress() {
        // Looks completely finished numerically: 100%, fill 1.0, full byte line.
        let mut full = progress();
        full.fill = 1.0;
        full.flow = 0.5;
        full.percent_text = "100%".to_owned();
        full.progress_text = "12.4 MB / 12.4 MB · 0 B/s".to_owned();
        let mut app = Harness::new(PickerSnapshot::sending(41, "2 个文件 · 12.4 MB", full));
        let height = content_height(&app.snapshot);
        assert_eq!(height, 214.0);
        let (mut ctx, mut target) = offscreen(height);
        let frame = ctx.frame(&mut target, &mut app);
        assert_eq!(frame.window_size, None);
        assert_eq!(app.action, None, "opening Sending never emits an intent");
        draw(&mut ctx, &mut target, &mut app);

        assert!(has_text(&ctx, "正在发送到 手机 A"));
        assert!(has_text(&ctx, "2 个文件 · 12.4 MB"));
        assert!(has_text(&ctx, "photo.jpg"));
        assert!(has_text(&ctx, "100%"));
        assert!(has_text(&ctx, "12.4 MB / 12.4 MB · 0 B/s"));
        assert!(has_text(&ctx, "取消发送"));
        for absent in ["已发送到 手机 A", "发送失败", "已取消发送", "关闭", "重试"]
        {
            assert!(!has_text(&ctx, absent), "Sending must not display {absent}");
        }
        assert_bounds(
            text_bounds(&ctx, "正在发送到 手机 A"),
            (48.0, 16.0, 404.0, 38.0),
            "sending title",
        );
        assert_bounds(
            text_bounds(&ctx, "2 个文件 · 12.4 MB"),
            (48.0, 36.0, 404.0, 54.0),
            "sending summary",
        );
        assert_bounds(
            text_bounds(&ctx, "photo.jpg"),
            (16.0, 83.0, 404.0, 103.0),
            "file name row",
        );
        assert_bounds(
            text_bounds(&ctx, "100%"),
            (16.0, 136.0, 68.0, 156.0),
            "percent box at x=0",
        );
        assert_bounds(
            text_bounds(&ctx, "12.4 MB / 12.4 MB · 0 B/s"),
            (68.0, 136.0, 404.0, 156.0),
            "progress line at x=52 inside padded column",
        );
        assert_bounds(
            text_bounds(&ctx, "取消发送"),
            (328.0, 170.0, 404.0, 202.0),
            "cancel-send fills 76x32",
        );

        let p = &app.view.probes;
        assert_eq!(
            p.bar.map(|r| (r.x, r.y, r.w, r.h)),
            Some((16.0, 111.0, 388.0, 15.0))
        );
        assert_rect(
            p.cancel_send.expect("cancel-send"),
            (328.0, 170.0, 76.0, 32.0),
            "cancel-send target",
        );
        assert!(p.close.is_none() && p.send.is_none() && p.cancel.is_none() && p.retry.is_none());
        assert!(p.rows.is_empty() && p.direct.is_empty());

        // Release on CancelSend: intent only. The snapshot, stage and rendered
        // screen stay Sending; in particular no immediate Cancelled result.
        let before = app.snapshot.clone();
        let cancel_send_at = center(app.view.probes.cancel_send.expect("cancel-send"));
        let pressed = click_at(&mut ctx, &mut target, &mut app, cancel_send_at);
        assert_eq!(pressed, Some(PickerIntent::CancelSend { round: 41 }));
        assert_eq!(app.snapshot, before, "host state untouched");
        assert!(has_text(&ctx, "正在发送到 手机 A"));
        assert!(!has_text(&ctx, "已取消发送"));
        assert_eq!(
            app.action, None,
            "the next frame does not repeat CancelSend"
        );

        // Only an explicit host-supplied outcome leaves Sending. VerifiedSuccess
        // is drawn on request and, like PushWindow, has no Close button because
        // the host hides it; the view itself has no timer and never hid it.
        let mut success = Harness::new(PickerSnapshot::result(
            42,
            "2 个文件 · 12.4 MB",
            PickerOutcome::VerifiedSuccess {
                target_name: "手机 A".to_owned(),
            },
        ));
        let height = content_height(&success.snapshot);
        assert_eq!(height, 95.0);
        let (mut sctx, mut starget) = offscreen(height);
        sctx.frame(&mut starget, &mut success);
        draw(&mut sctx, &mut starget, &mut success);
        assert!(has_text(&sctx, "已发送到 手机 A"));
        assert!(has_text(&sctx, "2 个文件 · 12.4 MB"));
        for absent in ["关闭", "取消发送", "发送失败", "已取消发送"] {
            assert!(
                !has_text(&sctx, absent),
                "VerifiedSuccess must not display {absent}"
            );
        }
        assert!(success.view.probes.close.is_none());
        assert!(success.view.probes.cancel_send.is_none());
        assert_eq!(success.view.tracked_round(), Some(42));
        assert_eq!(success.view.selected_keys(), &[] as &[SessionKey]);
        // Click where CancelSend was on Sending, and where Close would be on a
        // failure: the success screen is inert and emits no dismiss intent.
        for point in [(366.0, 186.0), (374.0, 127.0)] {
            assert_eq!(click_at(&mut sctx, &mut starget, &mut success, point), None);
        }
        assert_eq!(success.snapshot.round, 42);
        assert!(matches!(
            success.snapshot.stage,
            PickerStage::Result(PickerOutcome::VerifiedSuccess { .. })
        ));
    }

    #[test]
    fn offscreen_progress_bar_presents_host_fill_flow_and_indeterminate() {
        let mut half = progress();
        half.fill = 0.5;
        half.flow = 0.0;
        half.indeterminate = false;
        let mut app = Harness::new(PickerSnapshot::sending(51, "2 个文件 · 12.4 MB", half));
        let (mut ctx, mut target) = offscreen(214.0);
        // First frame lays out the canvas with zero paint size; second paints.
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(
            pixel_at(&target, 100, 118),
            0x0f7b0f,
            "determinate success fill inside flow band"
        );
        assert_eq!(
            pixel_at(&target, 300, 118),
            0xe4e4e4,
            "unfilled track stays HfxTheme.track"
        );

        // Indeterminate covers the whole inner bar even when fill is zero.
        let mut sweeping = progress();
        sweeping.fill = 0.0;
        sweeping.flow = 1.0;
        sweeping.indeterminate = true;
        sweeping.percent_text = String::new();
        app.view = PickerView::new();
        app.snapshot = PickerSnapshot::sending(52, "2 个文件 · 12.4 MB", sweeping);
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(
            pixel_at(&target, 100, 118),
            0x0f7b0f,
            "indeterminate full success fill"
        );
        assert_eq!(
            pixel_at(&target, 300, 118),
            0x0f7b0f,
            "indeterminate ignores zero fill"
        );
        assert!(has_text(&ctx, "正在发送到 手机 A"));
        assert!(!has_text(&ctx, "已发送到 手机 A"));

        // Non-finite / out-of-range presentation values are sanitized for paint
        // only; they do not panic or create any outcome.
        let mut wild = progress();
        wild.fill = f32::NAN;
        wild.flow = f32::INFINITY;
        app.snapshot = PickerSnapshot::sending(53, "2 个文件 · 12.4 MB", wild);
        draw(&mut ctx, &mut target, &mut app);
        draw(&mut ctx, &mut target, &mut app);
        assert_eq!(
            pixel_at(&target, 300, 118),
            0xe4e4e4,
            "NaN fill draws no progress"
        );
        assert_eq!(pixel_at(&target, 100, 118), 0xe4e4e4);
        assert!(matches!(app.snapshot.stage, PickerStage::Sending(_)));
        assert_eq!(app.action, None);
    }

    #[test]
    fn offscreen_failure_and_cancellation_are_explicit_visible_and_only_close() {
        let reason = "只发出 5.0 MB / 12.4 MB";
        let mut failed = Harness::new(PickerSnapshot::result(
            31,
            "2 个文件 · 12.4 MB",
            PickerOutcome::Failed {
                reason: reason.to_owned(),
            },
        ));
        let height = content_height(&failed.snapshot);
        assert_eq!(height, 155.0);
        let (mut ctx, mut target) = offscreen(height);
        let frame = ctx.frame(&mut target, &mut failed);
        assert_eq!(frame.window_size, None);
        assert_eq!(failed.action, None);
        draw(&mut ctx, &mut target, &mut failed);
        assert!(has_text(&ctx, "发送失败"));
        assert!(has_text(&ctx, reason));
        assert!(has_text(&ctx, "2 个文件 · 12.4 MB"));
        assert!(has_text(&ctx, "关闭"));
        for absent in ["已发送到 手机 A", "已取消发送", "取消发送", "重试", "取消"]
        {
            assert!(
                !has_text(&ctx, absent),
                "Failed result must not display {absent}"
            );
        }
        assert_bounds(
            text_bounds(&ctx, "发送失败"),
            (48.0, 16.0, 404.0, 38.0),
            "failed title",
        );
        assert_bounds(
            text_bounds(&ctx, reason),
            (16.0, 83.0, 404.0, 103.0),
            "red reason line",
        );
        assert_bounds(
            text_bounds(&ctx, "关闭"),
            (344.0, 111.0, 404.0, 143.0),
            "close fills 60x32",
        );
        assert_rect(
            failed.view.probes.close.expect("close"),
            (344.0, 111.0, 60.0, 32.0),
            "close target",
        );
        assert!(failed.view.probes.cancel_send.is_none() && failed.view.probes.cancel.is_none());
        assert_eq!(pixel_at(&target, 0, 0), 0xfbfbfb);
        assert_eq!(
            pixel_at(&target, 20, 68),
            0xececec,
            "result divider at y=68"
        );

        let before = failed.snapshot.clone();
        let close_at = center(failed.view.probes.close.expect("close"));
        let closed = click_at(&mut ctx, &mut target, &mut failed, close_at);
        assert_eq!(closed, Some(PickerIntent::Close { round: 31 }));
        assert_eq!(failed.snapshot, before);
        // No timer/auto-dismiss: without a host-supplied new snapshot the same
        // failure stays visible and closeable on later frames.
        draw(&mut ctx, &mut target, &mut failed);
        assert!(has_text(&ctx, "发送失败"));
        assert!(has_text(&ctx, reason));
        assert_eq!(failed.view.probes.close.is_some(), true);

        // Cancelled: grey phone/title/detail, explicit cancel wording, never the
        // red "发送失败" screen. Detail may be empty but the Close row remains.
        let detail = "已发出 5.0 MB / 12.4 MB";
        let mut cancelled = Harness::new(PickerSnapshot::result(
            32,
            "2 个文件 · 12.4 MB",
            PickerOutcome::Cancelled {
                detail: detail.to_owned(),
            },
        ));
        let height = content_height(&cancelled.snapshot);
        assert_eq!(height, 155.0);
        let (mut cctx, mut ctarget) = offscreen(height);
        draw(&mut cctx, &mut ctarget, &mut cancelled);
        assert!(has_text(&cctx, "已取消发送"));
        assert!(has_text(&cctx, detail));
        assert!(has_text(&cctx, "2 个文件 · 12.4 MB"));
        assert!(has_text(&cctx, "关闭"));
        for absent in ["发送失败", "已发送到 手机 A", "取消发送", "重试", "取消"]
        {
            assert!(
                !has_text(&cctx, absent),
                "Cancelled result must not display {absent}"
            );
        }
        assert_bounds(
            text_bounds(&cctx, "已取消发送"),
            (48.0, 16.0, 404.0, 38.0),
            "cancelled title",
        );
        assert_bounds(
            text_bounds(&cctx, detail),
            (16.0, 83.0, 404.0, 103.0),
            "grey already-sent line",
        );
        assert_rect(
            cancelled.view.probes.close.expect("close"),
            (344.0, 111.0, 60.0, 32.0),
            "close target",
        );
        assert!(
            cancelled.view.probes.cancel_send.is_none() && cancelled.view.probes.cancel.is_none()
        );
        // Re-rendering many frames does not shorten/enact any countdown: host
        // supplies both the 2s timing and the decision to dismiss.
        for _ in 0..3 {
            draw(&mut cctx, &mut ctarget, &mut cancelled);
        }
        assert!(has_text(&cctx, "已取消发送"));
        let close_at = center(cancelled.view.probes.close.expect("close"));
        let closed = click_at(&mut cctx, &mut ctarget, &mut cancelled, close_at);
        assert_eq!(closed, Some(PickerIntent::Close { round: 32 }));
        assert!(matches!(
            cancelled.snapshot.stage,
            PickerStage::Result(PickerOutcome::Cancelled { .. })
        ));

        let mut empty_detail = Harness::new(PickerSnapshot::result(
            33,
            "2 个文件 · 12.4 MB",
            PickerOutcome::Cancelled {
                detail: String::new(),
            },
        ));
        let height = content_height(&empty_detail.snapshot);
        let (mut ectx, mut etarget) = offscreen(height);
        draw(&mut ectx, &mut etarget, &mut empty_detail);
        assert!(has_text(&ectx, "已取消发送"));
        assert!(has_text(&ectx, "关闭"));
        assert!(!has_text(&ectx, "发送失败"));
        assert_rect(
            empty_detail.view.probes.close.expect("close"),
            (344.0, 111.0, 60.0, 32.0),
            "close target",
        );
        let close_at = center(empty_detail.view.probes.close.expect("close"));
        let closed = click_at(&mut ectx, &mut etarget, &mut empty_detail, close_at);
        assert_eq!(closed, Some(PickerIntent::Close { round: 33 }));
    }
}
